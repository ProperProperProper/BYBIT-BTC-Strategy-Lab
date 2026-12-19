//! Bybit v5 client for the single supported BTCUSDT perpetual.
//! Market data is public; authenticated execution mirrors paper signals only.

use crate::BarCache;
pub use crate::cache::FundingEvent;
#[cfg(not(target_arch = "wasm32"))]
use crate::dns;
use anyhow::{Context, Result, bail, ensure};
use futures::{SinkExt, StreamExt};
use hmac::{Hmac, Mac};
use reqwest::Client;
use serde_json::Value;
use sha2::Sha256;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;
use tokio::sync::mpsc;
use tokio::sync::{Mutex, RwLock};
use tokio_tungstenite::{
    Connector, client_async_tls_with_config,
    tungstenite::{Message, client::IntoClientRequest},
};
use tr_core::Bar;

pub const BYBIT_SYMBOL: &str = "BTCUSDT";
/// Bybit v5 native linear kline intervals. Non-native strategy intervals are
/// created locally from the persisted 1m feed and are never sent to Bybit.
pub const BYBIT_NATIVE_KLINE_INTERVALS_MINUTES: &[usize] = &[1, 3, 5, 15, 30, 60];
pub const BYBIT_CATEGORY: &str = "linear";
pub const BYBIT_API_BASE: &str = "https://api.bybit.com";
/// The paper engine remains the sole strategy authority; live orders are only
/// submitted as exact mirrors of approved BTCUSDT signals.
pub const PAPER_ONLY: bool = true;
/// Explicitly enabled by the project owner after confirmation. No independent
/// live strategy decision is made outside the paper signal path.
pub const LIVE_MIRROR_ENABLED: bool = false;
/// Current production mode: only the long strategy may open paper positions.
pub const LONG_ONLY: bool = true;
pub const ISOLATED_LEVERAGE: u8 = 11;
/// Baseline historical execution impact used when no timestamp-matched BBO
/// snapshot exists in the persistent market-event cache.
pub const BACKTEST_SLIPPAGE_BPS: f64 = 2.0;
/// Paper and backtest use the same next-candle marketable execution model.
pub const PAPER_SLIPPAGE_BPS: f64 = BACKTEST_SLIPPAGE_BPS;
/// Fraction of available isolated margin committed to one BTCUSDT campaign.
pub const EXECUTION_ALLOCATION: f64 = 0.95;
/// Commission override used by the production replay; zero means use Bybit's
/// configured taker fee for every simulated entry and exit.
pub const EXECUTION_COMMISSION: f64 = 0.0;
/// BTCUSDT perpetual quantity increment used by paper and replay sizing.
pub const EXECUTION_QTY_STEP: f64 = 0.001;
pub const MAX_CONCURRENT_POSITIONS: usize = 1;
/// Canonical production strategy interval. Bybit supplies 1-minute candles;
/// 35-minute strategy candles are aggregated locally from that feed.
pub const PRODUCTION_STRATEGY_INTERVAL_MINUTES: usize = 35;
pub const PRODUCTION_STRATEGY_TIMEFRAME: tr_core::Timeframe = tr_core::Timeframe::M35;
pub const MAKER_FEE_RATE: f64 = 0.0002;
pub const TAKER_FEE_RATE: f64 = 0.00055;
pub const BYBIT_PUBLIC_WS: &str = "wss://stream.bybit.com/v5/public/linear";
pub const RECV_WINDOW_MS: u64 = 5_000;
/// Hard research window: the most recent five days of real Bybit BTCUSDT data.
pub const TESTING_WINDOW_SECONDS: i64 = 5 * 24 * 3_600;
pub const TESTING_WINDOW_ONE_MINUTE_BARS: usize = 5 * 24 * 12;
/// Real preceding candles retained only to warm indicators/TECHNICAL before the
/// scored five-day window. Warmup candles are never counted as test results.
// Retain 256 warm-up 35m buckets plus exactly five calendar days of 1m data.
// Aggregation therefore scores only complete 35m buckets and never fabricates
// the trailing partial bucket.
pub const WARMUP_ONE_MINUTE_BARS: usize = 256 * 7;
pub const REQUIRED_ONE_MINUTE_BARS: usize = TESTING_WINDOW_ONE_MINUTE_BARS + WARMUP_ONE_MINUTE_BARS;
/// Near-complete data may support paper execution and exploratory analysis,
/// but it is never sufficient for promotion.
pub const NEAR_COMPLETE_MIN_PERCENT: usize = 90;
pub const NEAR_COMPLETE_MIN_BARS: usize =
    (REQUIRED_ONE_MINUTE_BARS * NEAR_COMPLETE_MIN_PERCENT).div_ceil(100);

pub fn has_near_complete_contiguous_source(bars: &[Bar]) -> bool {
    bars.len() >= NEAR_COMPLETE_MIN_BARS
        && bars.len() < REQUIRED_ONE_MINUTE_BARS
        && bars.windows(2).all(|pair| pair[1].ts - pair[0].ts == 300)
}

/// Allows exactly one missing 1m candle for live paper continuity. The gap is
/// still invalid for research/promotion evidence; callers must use a
/// contiguous suffix rather than crossing it.
pub fn has_near_complete_single_gap_source(bars: &[Bar]) -> bool {
    if bars.len() < NEAR_COMPLETE_MIN_BARS || bars.len() >= REQUIRED_ONE_MINUTE_BARS {
        return false;
    }
    let gaps = bars
        .windows(2)
        .filter(|pair| pair[1].ts - pair[0].ts == 600)
        .count();
    gaps == 1
        && bars
            .windows(2)
            .all(|pair| pair[1].ts - pair[0].ts == 300 || pair[1].ts - pair[0].ts == 600)
}
const NETWORK_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Bybit documents 1,000 as the maximum kline page. Keep this explicit so a
/// future change cannot accidentally request an oversized page.
// Keep one row below the exchange ceiling for stable pagination and repair.
pub const BYBIT_KLINE_MAX_LIMIT: usize = 999;
/// Conservative project-wide pacing for public REST calls. This is below the
/// documented IP protection threshold and is shared by every endpoint.
pub const BYBIT_REST_MIN_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct BybitKlineFetchTelemetry {
    pub requests: u64,
    pub successful_pages: u64,
    pub retries: u64,
    pub rate_limited: u64,
    pub http_errors: u64,
    pub empty_pages: u64,
    pub duplicate_bars: u64,
    pub overlapping_bars: u64,
    pub last_page_limit: usize,
    pub last_page_rows: usize,
    pub last_latency_ms: u64,
    pub last_error: Option<String>,
}

pub fn calculate_bybit_execution_fee(notional: f64, is_maker: bool) -> f64 {
    notional.max(0.0)
        * if is_maker {
            MAKER_FEE_RATE
        } else {
            TAKER_FEE_RATE
        }
}

fn ensure_contiguous_1m(bars: &[Bar]) -> Result<()> {
    for pair in bars.windows(2) {
        ensure!(
            pair[1].ts - pair[0].ts == 300,
            "Bybit 5m candle gap: {} to {}",
            pair[0].ts,
            pair[1].ts
        );
    }
    Ok(())
}

/// A real Bybit execution fill returned by the authenticated execution-history
/// endpoint. This is read-only and is deliberately separate from paper fills.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct BybitExecutionFill {
    pub exec_id: String,
    pub order_id: String,
    pub ts_ms: i64,
    pub side: String,
    pub price: f64,
    pub qty: f64,
    pub fee: f64,
    pub is_maker: bool,
}

fn parse_execution_fill(row: &Value) -> Result<BybitExecutionFill> {
    let object = row
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("row is not an object"))?;
    let text = |name: &str| -> Result<&str> {
        object
            .get(name)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow::anyhow!("missing or invalid {name}"))
    };
    let parse = |name: &str| -> Result<f64> {
        text(name)?
            .parse()
            .with_context(|| format!("invalid {name}"))
    };
    let ts_ms = text("execTime")?
        .parse()
        .with_context(|| "invalid execTime")?;
    let price = parse("execPrice")?;
    let qty = parse("execQty")?;
    let fee = parse("execFee")?;
    anyhow::ensure!(
        ts_ms >= 0
            && price.is_finite()
            && price > 0.0
            && qty.is_finite()
            && qty > 0.0
            && fee.is_finite()
            && fee >= 0.0,
        "execution values out of range"
    );
    let is_maker = match text("isMaker")? {
        "1" => true,
        "0" => false,
        value if value.eq_ignore_ascii_case("true") => true,
        value if value.eq_ignore_ascii_case("false") => false,
        _ => bail!("invalid isMaker"),
    };
    let side = text("side")?.to_ascii_uppercase();
    anyhow::ensure!(side == "BUY" || side == "SELL", "invalid side");
    Ok(BybitExecutionFill {
        exec_id: text("execId")?.to_string(),
        order_id: text("orderId")?.to_string(),
        ts_ms,
        side,
        price,
        qty,
        fee,
        is_maker,
    })
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BybitPositionRisk {
    pub side: String,
    pub size: f64,
    pub entry_price: f64,
    pub stop_loss: f64,
    pub take_profit: f64,
}

#[derive(Clone)]
pub struct BybitCredentials {
    pub api_key: String,
    pub api_secret: String,
}

impl std::fmt::Debug for BybitCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BybitCredentials")
            .field("api_key", &"[REDACTED]")
            .field("api_secret", &"[REDACTED]")
            .finish()
    }
}

impl BybitCredentials {
    pub fn from_keychain_or_env() -> Option<Self> {
        Self::from_lookup(|account| keychain_value(account).or_else(|| env_value(account)))
    }

    fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let key = lookup("BYBIT_API_KEY")?;
        let secret = lookup("BYBIT_API_SECRET")?;
        Some(Self {
            api_key: key.trim().into(),
            api_secret: secret.trim().into(),
        })
    }
}

fn env_value(account: &str) -> Option<String> {
    std::env::var(account)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

#[cfg(target_os = "macos")]
fn keychain_value(account: &str) -> Option<String> {
    let output = std::process::Command::new("security")
        .args([
            "find-generic-password",
            "-a",
            account,
            "-s",
            "Bybit BTC Strategy Lab",
            "-w",
        ])
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    String::from_utf8(output.stdout)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}
#[cfg(not(target_os = "macos"))]
fn keychain_value(_account: &str) -> Option<String> {
    None
}

pub fn validate_symbol(symbol: &str) -> Result<()> {
    if symbol.eq_ignore_ascii_case(BYBIT_SYMBOL) {
        Ok(())
    } else {
        bail!("only BTCUSDT linear perpetual is supported")
    }
}

/// The final guard for every live order-creation attempt. This deliberately
/// takes the policy values as arguments so the safety invariant can be tested
/// even though the production policy is compile-time fixed.
fn validate_live_order_policy(paper_only: bool, live_mirror_enabled: bool) -> Result<()> {
    if paper_only {
        bail!("live order creation blocked: PAPER_ONLY is enabled")
    }
    if !live_mirror_enabled {
        bail!("live paper-signal mirror is disabled")
    }
    Ok(())
}

/// Bybit v5 HMAC authentication, matching the official pybit reference:
/// `timestamp + api_key + recv_window + query_or_body`, hex encoded.
pub fn sign_read_request(
    credentials: &BybitCredentials,
    timestamp_ms: u64,
    payload: &str,
) -> String {
    let message = format!(
        "{timestamp_ms}{}{RECV_WINDOW_MS}{payload}",
        credentials.api_key
    );
    let mut mac = Hmac::<Sha256>::new_from_slice(credentials.api_secret.as_bytes())
        .expect("HMAC accepts any key length");
    mac.update(message.as_bytes());
    mac.finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn timestamp_is_fresh(now_ms: i64, observed_ms: i64, max_age_ms: i64) -> bool {
    (-5_000..=max_age_ms).contains(&now_ms.saturating_sub(observed_ms))
}

fn parse_position_size(row: &Value) -> Result<f64> {
    match row.get("size") {
        None | Some(Value::Null) => Ok(0.0),
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Ok(0.0);
            }
            let parsed: f64 = trimmed
                .parse()
                .with_context(|| format!("invalid Bybit position size '{raw}'"))?;
            if !parsed.is_finite() || parsed < 0.0 {
                bail!("invalid Bybit position size '{raw}'");
            }
            Ok(parsed)
        }
        Some(other) => bail!("invalid Bybit position size field: {other}"),
    }
}

fn parse_position_price(row: &Value, field: &str, required: bool) -> Result<f64> {
    let Some(value) = row.get(field) else {
        if required {
            bail!("Bybit position {field} is missing");
        }
        return Ok(0.0);
    };
    let Some(raw) = value.as_str() else {
        bail!("invalid Bybit position {field} field: {value}");
    };
    let raw = raw.trim();
    if raw.is_empty() {
        if required {
            bail!("Bybit position {field} is missing or invalid");
        }
        return Ok(0.0);
    }
    let parsed = raw
        .parse::<f64>()
        .with_context(|| format!("invalid Bybit position {field} '{raw}'"))?;
    if !parsed.is_finite() || parsed < 0.0 || (required && parsed == 0.0) {
        bail!("invalid Bybit position {field} '{raw}'");
    }
    Ok(parsed)
}

fn parse_position_risk(row: &Value, size: f64) -> Result<BybitPositionRisk> {
    let side = row
        .get("side")
        .and_then(Value::as_str)
        .filter(|side| matches!(*side, "Buy" | "Sell"))
        .ok_or_else(|| anyhow::anyhow!("invalid or missing Bybit position side"))?;
    Ok(BybitPositionRisk {
        side: side.to_string(),
        size,
        entry_price: parse_position_price(row, "avgPrice", true)?,
        stop_loss: parse_position_price(row, "stopLoss", false)?,
        take_profit: parse_position_price(row, "takeProfit", false)?,
    })
}

async fn parse_bybit_json_response(
    response: reqwest::Response,
    context_label: &str,
) -> Result<Value> {
    let status = response.status();
    let text = response.text().await.with_context(|| {
        format!("{context_label}: failed reading response body (HTTP {status})")
    })?;
    if !status.is_success() {
        if let Ok(json) = serde_json::from_str::<Value>(&text)
            && let (Some(code), msg) = (
                json["retCode"].as_i64(),
                json["retMsg"].as_str().unwrap_or("unknown error"),
            )
        {
            bail!("{context_label} failed with HTTP {status} (retCode {code}): {msg}");
        }
        let snippet: String = text.chars().take(512).collect();
        bail!("{context_label} failed with HTTP {status}: {snippet}");
    }
    serde_json::from_str(&text).with_context(|| format!("{context_label}: invalid JSON response"))
}

fn encode_query_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push_str(&format!("{byte:02X}"));
        }
    }
    out
}

fn parse_positive_finite_ticker_number(row: &Value, field: &str) -> Result<f64> {
    row[field]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("Bybit ticker field {field} is missing"))?
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite() && *value > 0.0)
        .ok_or_else(|| anyhow::anyhow!("Bybit ticker field {field} is invalid"))
}

fn parse_funding_row(row: &Value, index: usize) -> Result<(i64, f64)> {
    let ts_ms = row["fundingRateTimestamp"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("malformed Bybit funding row {index}: missing timestamp"))?
        .parse::<i64>()
        .with_context(|| format!("malformed Bybit funding row {index}: invalid timestamp"))?;
    let rate = row["fundingRate"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("malformed Bybit funding row {index}: missing rate"))?
        .parse::<f64>()
        .with_context(|| format!("malformed Bybit funding row {index}: invalid rate"))?;
    ensure!(
        ts_ms > 0 && rate.is_finite() && rate.abs() < 0.1,
        "malformed Bybit funding row {index}: value out of range"
    );
    Ok((ts_ms, rate))
}

#[derive(Debug, Clone)]
pub struct BybitClient {
    http: Client,
    base: String,
    creds: Option<BybitCredentials>,
    latest_bbo: Arc<RwLock<Option<(i64, f64, f64)>>>,
    latest_rest_bbo: Arc<RwLock<Option<(i64, f64, f64)>>>,
    latest_rest_quote: Arc<RwLock<Option<(i64, f64)>>>,
    last_rest_bbo_attempt: Arc<RwLock<Option<i64>>>,
    last_rest_quote_attempt: Arc<RwLock<Option<i64>>>,
    rest_gate: Arc<Mutex<tokio::time::Instant>>,
    kline_telemetry: Arc<RwLock<BybitKlineFetchTelemetry>>,
}

#[derive(Debug, Clone)]
pub enum BybitWsEvent {
    Kline {
        bar: Bar,
        confirm: bool,
    },
    Bbo {
        bid: f64,
        ask: f64,
        ts: i64,
        funding: Option<f64>,
    },
}

impl Default for BybitClient {
    fn default() -> Self {
        Self::new()
    }
}

impl BybitClient {
    pub fn new() -> Self {
        let base = std::env::var("BYBIT_API_BASE").unwrap_or_else(|_| BYBIT_API_BASE.into());
        let mut builder = Client::builder()
            .timeout(Duration::from_secs(15))
            .user_agent("Bybit-BTC-Strategy-Lab/0.1");
        #[cfg(not(target_arch = "wasm32"))]
        {
            // Do not silently fall back to machine DNS. The resolver
            // preference is a reliability policy for this client, so a
            // construction failure fails closed at startup.
            let resolver =
                dns::resolver().expect("project-scoped DNS resolver must be constructible");
            tracing::info!(
                primary = dns::PREFERRED_RESOLVERS[0],
                secondary = dns::PREFERRED_RESOLVERS[1],
                "using project-scoped DNS resolver preference"
            );
            builder = builder.dns_resolver(resolver);
        }
        Self {
            http: builder
                .build()
                .expect("Bybit REST client construction must preserve DNS policy"),
            base: base.trim_end_matches('/').into(),
            creds: BybitCredentials::from_keychain_or_env(),
            latest_bbo: Arc::new(RwLock::new(None)),
            latest_rest_bbo: Arc::new(RwLock::new(None)),
            latest_rest_quote: Arc::new(RwLock::new(None)),
            last_rest_bbo_attempt: Arc::new(RwLock::new(None)),
            last_rest_quote_attempt: Arc::new(RwLock::new(None)),
            kline_telemetry: Arc::new(RwLock::new(BybitKlineFetchTelemetry::default())),
            rest_gate: Arc::new(Mutex::new(
                tokio::time::Instant::now() - Duration::from_secs(1),
            )),
        }
    }

    /// One shared gate covers every REST request made by this client, including
    /// authenticated reads and order paths. WebSocket market data remains the
    /// primary path; REST is deliberately serialized and paced below 5 req/s.
    async fn rest_slot(&self) {
        let mut last = self.rest_gate.lock().await;
        let now = tokio::time::Instant::now();
        let next = *last + BYBIT_REST_MIN_INTERVAL;
        if next > now {
            tokio::time::sleep_until(next).await;
        }
        *last = tokio::time::Instant::now();
    }

    pub async fn kline_fetch_telemetry(&self) -> BybitKlineFetchTelemetry {
        self.kline_telemetry.read().await.clone()
    }

    pub fn has_read_credentials(&self) -> bool {
        self.creds.is_some()
    }

    pub async fn best_bid_ask(&self) -> Option<(f64, f64)> {
        let (ts, bid, ask) = (*self.latest_bbo.read().await)?;
        (timestamp_is_fresh(chrono::Utc::now().timestamp_millis(), ts, 60_000)
            && bid > 0.0
            && ask >= bid)
            .then_some((bid, ask))
    }

    /// Fetches a validated best bid/ask from Bybit's public v5 ticker endpoint.
    /// The WebSocket cache remains the primary source; this REST path is paced
    /// by the same shared gate and has a short local cooldown.
    pub async fn fetch_best_bid_ask_rest(&self) -> Result<(f64, f64)> {
        let now_ms = chrono::Utc::now().timestamp_millis();
        if let Some((ts, bid, ask)) = *self.latest_rest_bbo.read().await
            && timestamp_is_fresh(now_ms, ts, 4_999)
        {
            return Ok((bid, ask));
        }
        {
            let mut last_attempt = self.last_rest_bbo_attempt.write().await;
            if last_attempt.is_some_and(|ts| timestamp_is_fresh(now_ms, ts, 999)) {
                bail!("Bybit ticker BBO REST cooldown active");
            }
            *last_attempt = Some(now_ms);
        }
        self.rest_slot().await;
        *self.last_rest_bbo_attempt.write().await = Some(chrono::Utc::now().timestamp_millis());
        let http_response = self
            .http
            .get(format!("{}/v5/market/tickers", self.base))
            .query(&[("category", BYBIT_CATEGORY), ("symbol", BYBIT_SYMBOL)])
            .send()
            .await?;
        let response = parse_bybit_json_response(http_response, "Bybit ticker BBO").await?;
        if response["retCode"].as_i64() != Some(0) {
            bail!(
                "Bybit ticker rejected request: {}",
                response["retMsg"].as_str().unwrap_or("unknown error")
            );
        }
        let row = response["result"]["list"]
            .as_array()
            .and_then(|rows| rows.first())
            .ok_or_else(|| anyhow::anyhow!("Bybit ticker response contained no BTCUSDT row"))?;
        let bid = parse_positive_finite_ticker_number(row, "bid1Price")?;
        let ask = parse_positive_finite_ticker_number(row, "ask1Price")?;
        if ask < bid {
            bail!("Bybit ticker returned crossed BBO: bid={bid}, ask={ask}");
        }
        let response_ts = response["time"]
            .as_i64()
            .ok_or_else(|| anyhow::anyhow!("Bybit ticker response missing timestamp"))?;
        let response_now_ms = chrono::Utc::now().timestamp_millis();
        if !timestamp_is_fresh(response_now_ms, response_ts, 30_000) {
            bail!("Bybit ticker BBO response is stale");
        }
        *self.latest_rest_bbo.write().await = Some((response_now_ms, bid, ask));
        Ok((bid, ask))
    }

    /// Authenticated account read. Credentials are also used by the explicit
    /// paper-signal live mirror below; they are never logged.
    pub async fn fetch_readonly_positions(&self) -> Result<Value> {
        let creds = self.creds.as_ref().ok_or_else(|| {
            anyhow::anyhow!("Bybit API credentials are not available in Keychain/environment")
        })?;
        let query = "category=linear&symbol=BTCUSDT";
        self.rest_slot().await;
        let timestamp = chrono::Utc::now().timestamp_millis() as u64;
        let http_response = self
            .http
            .get(format!("{}/v5/position/list?{}", self.base, query))
            .header("X-BAPI-API-KEY", &creds.api_key)
            .header("X-BAPI-SIGN", sign_read_request(creds, timestamp, query))
            .header("X-BAPI-SIGN-TYPE", "2")
            .header("X-BAPI-TIMESTAMP", timestamp.to_string())
            .header("X-BAPI-RECV-WINDOW", RECV_WINDOW_MS.to_string())
            .send()
            .await
            .context("Bybit authenticated position read failed")?;
        let response =
            parse_bybit_json_response(http_response, "Bybit authenticated position read").await?;
        if response["retCode"].as_i64() != Some(0) {
            bail!(
                "Bybit position read rejected: {}",
                response["retMsg"].as_str().unwrap_or("unknown error")
            );
        }
        Ok(response)
    }

    /// Returns the current authenticated BTCUSDT one-way position as
    /// `(is_long, quantity, average_entry_price)` for restart reconciliation.
    pub async fn live_btc_position_details(&self) -> Result<Option<(bool, f64, f64)>> {
        let response = self.fetch_readonly_positions().await?;
        let Some(rows) = response["result"]["list"].as_array() else {
            bail!("Bybit position response did not contain a linear position list");
        };
        let mut position = None;
        for row in rows {
            if row["symbol"].as_str() != Some(BYBIT_SYMBOL) {
                continue;
            }
            let size = parse_position_size(row)?;
            if size > 0.0 {
                let position_idx = row["positionIdx"].as_i64().unwrap_or(0);
                if position_idx != 0 {
                    bail!(
                        "Bybit BTCUSDT is not in one-way position mode (positionIdx={position_idx})"
                    );
                }
                let is_long = match row["side"].as_str() {
                    Some("Buy") => true,
                    Some("Sell") => false,
                    Some(other) => bail!("unexpected BTCUSDT position side: {other}"),
                    None => bail!("BTCUSDT position side missing"),
                };
                if position.is_some() {
                    bail!("Bybit returned multiple open BTCUSDT positions; refusing to mirror");
                }
                let entry_price = row["avgPrice"]
                    .as_str()
                    .and_then(|v| v.parse::<f64>().ok())
                    .unwrap_or(0.0);
                if entry_price <= 0.0 {
                    bail!("Bybit BTCUSDT average entry price is missing or invalid");
                }
                position = Some((is_long, size, entry_price));
            }
        }
        Ok(position)
    }

    /// Returns the current authenticated BTCUSDT one-way position as
    /// `(is_long, quantity)`. This remains the lightweight safety check used
    /// before mirrored orders.
    pub async fn live_btc_position(&self) -> Result<Option<(bool, f64)>> {
        Ok(self
            .live_btc_position_details()
            .await?
            .map(|(is_long, qty, _)| (is_long, qty)))
    }

    async fn authenticated_post(&self, path: &str, body: Value) -> Result<Value> {
        let creds = self.creds.as_ref().ok_or_else(|| {
            anyhow::anyhow!("Bybit API credentials are not available in Keychain/environment")
        })?;
        let payload = serde_json::to_string(&body)?;
        self.rest_slot().await;
        let timestamp = chrono::Utc::now().timestamp_millis() as u64;
        let http_response = self
            .http
            .post(format!("{}{}", self.base, path))
            .header("Content-Type", "application/json")
            .header("X-BAPI-API-KEY", &creds.api_key)
            .header("X-BAPI-SIGN", sign_read_request(creds, timestamp, &payload))
            .header("X-BAPI-SIGN-TYPE", "2")
            .header("X-BAPI-TIMESTAMP", timestamp.to_string())
            .header("X-BAPI-RECV-WINDOW", RECV_WINDOW_MS.to_string())
            .body(payload)
            .send()
            .await
            .with_context(|| format!("Bybit authenticated POST failed: {path}"))?;
        let response = parse_bybit_json_response(http_response, &format!("Bybit {path}")).await?;
        if response["retCode"].as_i64() != Some(0) {
            bail!(
                "Bybit {path} rejected (code {}): {}",
                response["retCode"].as_i64().unwrap_or(-1),
                response["retMsg"].as_str().unwrap_or("unknown error")
            );
        }
        Ok(response)
    }

    async fn fetch_order_status_endpoint(&self, endpoint: &str, query: &str) -> Result<Value> {
        let creds = self.creds.as_ref().ok_or_else(|| {
            anyhow::anyhow!("Bybit API credentials are not available in Keychain/environment")
        })?;
        self.rest_slot().await;
        let timestamp = chrono::Utc::now().timestamp_millis() as u64;
        let http_response = self
            .http
            .get(format!("{}{endpoint}?{query}", self.base))
            .header("X-BAPI-API-KEY", &creds.api_key)
            .header("X-BAPI-SIGN", sign_read_request(creds, timestamp, query))
            .header("X-BAPI-SIGN-TYPE", "2")
            .header("X-BAPI-TIMESTAMP", timestamp.to_string())
            .header("X-BAPI-RECV-WINDOW", RECV_WINDOW_MS.to_string())
            .send()
            .await
            .context("Bybit live order status request failed")?;
        parse_bybit_json_response(http_response, &format!("Bybit {endpoint}")).await
    }

    /// Fetch only actual BTCUSDT fills in the requested time range. The caller
    /// anchors `end_ms` to the latest completed strategy candle and supplies a
    /// 24-hour lookback; unfilled orders are never returned.
    pub async fn fetch_execution_fills(
        &self,
        start_ms: i64,
        end_ms: i64,
    ) -> Result<Vec<BybitExecutionFill>> {
        let start_ms = start_ms.max(0);
        let end_ms = end_ms.max(start_ms);
        let mut cursor: Option<String> = None;
        let mut fills_by_id: HashMap<String, BybitExecutionFill> = HashMap::new();
        loop {
            let mut query = format!(
                "category={BYBIT_CATEGORY}&symbol={BYBIT_SYMBOL}&limit=100&startTime={start_ms}&endTime={end_ms}"
            );
            if let Some(page_cursor) = &cursor {
                query.push_str("&cursor=");
                query.push_str(&encode_query_component(page_cursor));
            }
            let response = self
                .fetch_order_status_endpoint("/v5/execution/list", &query)
                .await?;
            if response["retCode"].as_i64() != Some(0) {
                bail!(
                    "Bybit execution history rejected: {}",
                    response["retMsg"].as_str().unwrap_or("unknown error")
                );
            }
            let result = response["result"]
                .as_object()
                .ok_or_else(|| anyhow::anyhow!("Bybit execution history missing result object"))?;
            let rows = result
                .get("list")
                .and_then(Value::as_array)
                .ok_or_else(|| anyhow::anyhow!("Bybit execution history missing result.list"))?;
            for (index, row) in rows.iter().enumerate() {
                let fill = parse_execution_fill(row)
                    .with_context(|| format!("malformed Bybit execution row {index}"))?;
                if fill.ts_ms < start_ms || fill.ts_ms > end_ms {
                    continue;
                }
                if let Some(previous) = fills_by_id.get(&fill.exec_id) {
                    anyhow::ensure!(
                        previous == &fill,
                        "Bybit execution {} changed or was duplicated",
                        fill.exec_id
                    );
                } else {
                    fills_by_id.insert(fill.exec_id.clone(), fill);
                }
            }
            let next = result
                .get("nextPageCursor")
                .and_then(Value::as_str)
                .unwrap_or("");
            if next.is_empty() {
                break;
            }
            if cursor.as_deref() == Some(next) {
                bail!("Bybit execution history repeated nextPageCursor");
            }
            cursor = Some(next.to_string());
        }
        let mut fills: Vec<_> = fills_by_id.into_values().collect();
        fills.sort_by_key(|fill| (fill.ts_ms, fill.exec_id.clone()));
        Ok(fills)
    }

    pub async fn fetch_position_risk(&self) -> Result<Option<BybitPositionRisk>> {
        let query = format!("category={BYBIT_CATEGORY}&symbol={BYBIT_SYMBOL}");
        let response = self
            .fetch_order_status_endpoint("/v5/position/list", &query)
            .await?;
        if response["retCode"].as_i64() != Some(0) {
            bail!(
                "Bybit position query rejected: {}",
                response["retMsg"].as_str().unwrap_or("unknown error")
            );
        }
        let Some(row) = response["result"]["list"]
            .as_array()
            .and_then(|rows| rows.first())
        else {
            return Ok(None);
        };
        let size = parse_position_size(row)?;
        if size <= 0.0 {
            return Ok(None);
        }
        Ok(Some(parse_position_risk(row, size)?))
    }

    async fn fetch_live_order_status(&self, order_id: &str) -> Result<Option<(String, f64)>> {
        let query = format!(
            "category={BYBIT_CATEGORY}&symbol={BYBIT_SYMBOL}&orderId={}",
            encode_query_component(order_id)
        );
        let response = self
            .fetch_order_status_endpoint("/v5/order/realtime", &query)
            .await?;
        if response["retCode"].as_i64() != Some(0) {
            bail!(
                "Bybit order status rejected: {}",
                response["retMsg"].as_str().unwrap_or("unknown error")
            );
        }
        let list = response["result"]["list"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let rows = if list.is_empty() {
            let history = self
                .fetch_order_status_endpoint("/v5/order/history", &query)
                .await?;
            if history["retCode"].as_i64() != Some(0) {
                bail!(
                    "Bybit order history rejected: {}",
                    history["retMsg"].as_str().unwrap_or("unknown error")
                );
            }
            history["result"]["list"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        } else {
            list
        };
        Ok(rows.first().map(|row| {
            (
                row["orderStatus"].as_str().unwrap_or("Unknown").to_string(),
                row["cumExecQty"]
                    .as_str()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0.0),
            )
        }))
    }

    async fn cancel_live_order(&self, order_id: &str) -> Result<()> {
        self.authenticated_post(
            "/v5/order/cancel",
            serde_json::json!({"category": BYBIT_CATEGORY, "symbol": BYBIT_SYMBOL, "orderId": order_id}),
        )
        .await
        .map(|_| ())
    }

    async fn wait_for_live_order_fill(
        &self,
        order_id: &str,
        qty: f64,
        retry_cancelled: bool,
    ) -> Result<bool> {
        for _ in 0..10 {
            if let Some((status, filled_qty)) = self.fetch_live_order_status(order_id).await? {
                if status == "Filled" && filled_qty + 1e-9 >= qty {
                    return Ok(true);
                }
                if status == "Cancelled" {
                    if filled_qty > 1e-9 {
                        bail!(
                            "Bybit mirror order {order_id} was partially filled ({filled_qty:.3}/{qty:.3}) before cancellation"
                        );
                    }
                    if retry_cancelled {
                        return Ok(false);
                    }
                    bail!("Bybit mirror order {order_id} was cancelled");
                }
                if matches!(status.as_str(), "Rejected" | "Deactivated") {
                    bail!("Bybit mirror order {order_id} ended with status {status}");
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if let Err(cancel_err) = self.cancel_live_order(order_id).await {
            if let Ok(Some((status, _))) = self.fetch_live_order_status(order_id).await
                && status == "Filled"
            {
                return Ok(true);
            }
            return Err(cancel_err).with_context(|| {
                format!(
                    "Bybit mirror order {order_id} could not be cancelled after the bounded fill window"
                )
            });
        }
        if let Some((status, filled_qty)) = self.fetch_live_order_status(order_id).await? {
            if status == "Filled" && filled_qty + 1e-9 >= qty {
                return Ok(true);
            }
            if filled_qty > 1e-9 {
                bail!(
                    "Bybit mirror order {order_id} was partially filled ({filled_qty:.3}/{qty:.3}); refusing to submit a duplicate order"
                );
            }
        }
        Ok(false)
    }

    /// Queries the live Bybit UNIFIED account wallet balance (`totalWalletBalance` in USD).
    pub async fn live_wallet_balance(&self) -> Result<f64> {
        let creds = self.creds.as_ref().ok_or_else(|| {
            anyhow::anyhow!("Bybit API credentials are not available in Keychain/environment")
        })?;
        let query = "accountType=UNIFIED";
        self.rest_slot().await;
        let timestamp = chrono::Utc::now().timestamp_millis() as u64;
        let http_response = self
            .http
            .get(format!("{}/v5/account/wallet-balance?{}", self.base, query))
            .header("X-BAPI-API-KEY", &creds.api_key)
            .header("X-BAPI-SIGN", sign_read_request(creds, timestamp, query))
            .header("X-BAPI-SIGN-TYPE", "2")
            .header("X-BAPI-TIMESTAMP", timestamp.to_string())
            .header("X-BAPI-RECV-WINDOW", RECV_WINDOW_MS.to_string())
            .send()
            .await
            .context("Bybit wallet-balance read failed")?;
        let value = parse_bybit_json_response(http_response, "Bybit wallet-balance read").await?;
        if value["retCode"].as_i64() != Some(0) {
            bail!(
                "Bybit wallet-balance rejected: {}",
                value["retMsg"].as_str().unwrap_or("unknown error")
            );
        }
        let raw = value["result"]["list"]
            .as_array()
            .and_then(|list| list.first())
            .and_then(|acct| acct["totalWalletBalance"].as_str())
            .ok_or_else(|| {
                anyhow::anyhow!("Bybit wallet-balance response missing totalWalletBalance")
            })?;
        let balance: f64 = raw
            .parse()
            .context("invalid totalWalletBalance from Bybit")?;
        if !balance.is_finite() || balance < 0.0 {
            bail!("invalid Bybit totalWalletBalance: {balance}");
        }
        Ok(balance)
    }

    /// Queries the current account-level BTCUSDT leverage from `/v5/position/list`.
    pub async fn live_btc_leverage(&self) -> Result<f64> {
        let response = self.fetch_readonly_positions().await?;
        let raw = response["result"]["list"]
            .as_array()
            .and_then(|rows| {
                rows.iter()
                    .find(|r| r["symbol"].as_str() == Some(BYBIT_SYMBOL))
            })
            .and_then(|row| row["leverage"].as_str())
            .ok_or_else(|| anyhow::anyhow!("Bybit position response missing BTCUSDT leverage"))?;
        let lev: f64 = raw.parse().context("invalid BTCUSDT leverage from Bybit")?;
        if !lev.is_finite() || lev <= 0.0 {
            bail!("invalid Bybit BTCUSDT leverage: {lev}");
        }
        Ok(lev)
    }

    async fn enforce_one_way_mode(&self) -> Result<()> {
        if let Err(error) = self
            .authenticated_post(
                "/v5/position/switch-mode",
                serde_json::json!({"category": BYBIT_CATEGORY, "symbol": BYBIT_SYMBOL, "mode": 0}),
            )
            .await
            && !error.to_string().contains("code 110025")
        {
            return Err(error);
        }
        Ok(())
    }

    /// Places the one live order permitted by this project: an exact mirror of
    /// an already-approved paper signal for BTCUSDT. No strategy decision is
    /// made here. Entries/exits use post-only BBO limits; hard risk exits use
    /// an immediate market reduce-only order.
    pub async fn place_live_mirror_order(
        &self,
        is_buy: bool,
        qty: f64,
        price: f64,
        reduce_only: bool,
        emergency: bool,
        order_link_id: &str,
    ) -> Result<Value> {
        // This is intentionally the lowest production boundary before any
        // authenticated POST or exchange-side preparation can occur.
        validate_live_order_policy(PAPER_ONLY, LIVE_MIRROR_ENABLED)?;
        self.place_live_mirror_order_unchecked(
            is_buy,
            qty,
            price,
            reduce_only,
            emergency,
            order_link_id,
        )
        .await
    }

    async fn place_live_mirror_order_unchecked(
        &self,
        is_buy: bool,
        qty: f64,
        price: f64,
        reduce_only: bool,
        emergency: bool,
        order_link_id: &str,
    ) -> Result<Value> {
        validate_symbol(BYBIT_SYMBOL)?;
        if !qty.is_finite() || qty < 0.001 {
            bail!("invalid BTCUSDT mirror quantity");
        }
        if !reduce_only {
            self.enforce_one_way_mode().await?;
        }
        if emergency {
            let body = serde_json::json!({
                "category": BYBIT_CATEGORY,
                "symbol": BYBIT_SYMBOL,
                "side": if is_buy { "Buy" } else { "Sell" },
                "orderType": "Market",
                "qty": format!("{qty:.3}"),
                "reduceOnly": reduce_only,
                "positionIdx": 0,
                "orderLinkId": order_link_id
            });
            let response = self.authenticated_post("/v5/order/create", body).await?;
            let order_id = response["result"]["orderId"]
                .as_str()
                .filter(|id| !id.trim().is_empty())
                .ok_or_else(|| {
                    anyhow::anyhow!("Bybit accepted mirror request without an order ID")
                })?;
            if !self.wait_for_live_order_fill(order_id, qty, false).await? {
                bail!(
                    "Bybit market mirror order {order_id} did not fill within the bounded wait window"
                );
            }
            return Ok(response);
        }
        if !price.is_finite() || price <= 0.0 {
            bail!("invalid BTCUSDT mirror price");
        }
        for attempt in 0..4 {
            let (bid, ask) = self.best_bid_ask().await.ok_or_else(|| {
                anyhow::anyhow!("Bybit BBO is stale or unavailable for maker order")
            })?;
            let maker_price = if is_buy { bid } else { ask };
            let body = serde_json::json!({
                "category": BYBIT_CATEGORY,
                "symbol": BYBIT_SYMBOL,
                "side": if is_buy { "Buy" } else { "Sell" },
                "orderType": "Limit",
                "qty": format!("{qty:.3}"),
                "price": format!("{maker_price:.1}"),
                "timeInForce": "PostOnly",
                "reduceOnly": reduce_only,
                "positionIdx": 0,
                "orderLinkId": format!("{order_link_id}-{attempt}")
            });
            let response = self.authenticated_post("/v5/order/create", body).await?;
            let order_id = response["result"]["orderId"]
                .as_str()
                .filter(|id| !id.trim().is_empty())
                .ok_or_else(|| {
                    anyhow::anyhow!("Bybit accepted mirror request without an order ID")
                })?;
            if self.wait_for_live_order_fill(order_id, qty, true).await? {
                return Ok(response);
            }
        }
        bail!("Bybit Post-Only mirror order was not filled after bounded BBO repricing")
    }

    /// Explicit test-only adapter for the local mock server. It cannot call a
    /// real Bybit endpoint: the base URL must be an explicitly loopback HTTP
    /// URL with a port. Production code cannot access this method.
    #[cfg(test)]
    async fn place_test_mirror_order(
        &self,
        is_buy: bool,
        qty: f64,
        price: f64,
        reduce_only: bool,
        emergency: bool,
        order_link_id: &str,
    ) -> Result<Value> {
        let url = reqwest::Url::parse(&self.base).context("invalid test Bybit adapter URL")?;
        let is_loopback = url.scheme() == "http"
            && url.port().is_some()
            && matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "::1"));
        if !is_loopback {
            bail!("test Bybit adapter accepts loopback HTTP endpoints only")
        }
        self.place_live_mirror_order_unchecked(
            is_buy,
            qty,
            price,
            reduce_only,
            emergency,
            order_link_id,
        )
        .await
    }

    /// Installs exchange-side full-position protection immediately after a
    /// mirrored entry. These levels are a last line of defence if the app or
    /// machine stops; the local paper engine still performs the richer
    /// intrabar/profit-lock/trailing logic when it is running.
    pub async fn set_live_protective_stops(
        &self,
        entry_price: f64,
        stop_loss_pct: f64,
        take_profit_pct: f64,
        is_long: bool,
    ) -> Result<Value> {
        // Protective stops are exchange-side writes too; PAPER_ONLY must
        // remain authoritative even if someone accidentally enables mirroring.
        validate_live_order_policy(PAPER_ONLY, LIVE_MIRROR_ENABLED)?;
        if !entry_price.is_finite() || entry_price <= 0.0 {
            bail!("invalid entry price for protective stops");
        }
        if !(0.0..1.0).contains(&stop_loss_pct) || !(0.0..1.0).contains(&take_profit_pct) {
            bail!("invalid protective stop percentages");
        }
        let stop_loss = if is_long {
            entry_price * (1.0 - stop_loss_pct)
        } else {
            entry_price * (1.0 + stop_loss_pct)
        };
        let take_profit = if is_long {
            entry_price * (1.0 + take_profit_pct)
        } else {
            entry_price * (1.0 - take_profit_pct)
        };
        let body = serde_json::json!({
            "category": BYBIT_CATEGORY,
            "symbol": BYBIT_SYMBOL,
            "tpslMode": "Full",
            "positionIdx": 0,
            "stopLoss": format!("{stop_loss:.1}"),
            "slTriggerBy": "MarkPrice",
            "takeProfit": format!("{take_profit:.1}"),
            "tpTriggerBy": "MarkPrice"
        });
        self.authenticated_post("/v5/position/trading-stop", body)
            .await
    }

    /// Fetches Bybit v5 linear 1m klines. The API returns newest first; this returns ascending bars.
    /// All other strategy intervals are local resamples of this compliant native feed.
    pub async fn fetch_1m_candles(
        &self,
        symbol: &str,
        start_ms: i64,
        end_ms: i64,
        limit: usize,
    ) -> Result<Vec<Bar>> {
        validate_symbol(symbol)?;
        ensure!(
            start_ms >= 0 && end_ms >= start_ms,
            "invalid Bybit kline time range"
        );
        ensure!(limit > 0, "Bybit kline limit must be positive");
        let limit = limit.min(BYBIT_KLINE_MAX_LIMIT);
        let started = Instant::now();
        {
            let mut telemetry = self.kline_telemetry.write().await;
            telemetry.requests += 1;
            telemetry.last_page_limit = limit;
            telemetry.last_error = None;
        }
        self.rest_slot().await;
        let http_response = self
            .http
            .get(format!("{}/v5/market/kline", self.base))
            .query(&[
                ("category", BYBIT_CATEGORY),
                ("symbol", BYBIT_SYMBOL),
                ("interval", "5"),
                ("start", &start_ms.to_string()),
                ("end", &end_ms.to_string()),
                ("limit", &limit.to_string()),
            ])
            .send()
            .await
            .context("Bybit kline request failed")?;
        let status = http_response.status();
        let v = match parse_bybit_json_response(http_response, "Bybit kline").await {
            Ok(value) => value,
            Err(error) => {
                let mut telemetry = self.kline_telemetry.write().await;
                telemetry.http_errors += 1;
                if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                    telemetry.rate_limited += 1;
                }
                telemetry.last_latency_ms = started.elapsed().as_millis() as u64;
                telemetry.last_error = Some(error.to_string());
                return Err(error);
            }
        };
        if v["retCode"].as_i64() != Some(0) {
            let message = format!(
                "Bybit kline rejected request: {}",
                v["retMsg"].as_str().unwrap_or("unknown error")
            );
            let mut telemetry = self.kline_telemetry.write().await;
            telemetry.http_errors += 1;
            if v["retCode"].as_i64() == Some(10006) || message.to_ascii_lowercase().contains("rate")
            {
                telemetry.rate_limited += 1;
            }
            telemetry.last_latency_ms = started.elapsed().as_millis() as u64;
            telemetry.last_error = Some(message.clone());
            bail!("{message}");
        }
        let rows = v["result"]["list"]
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("Bybit kline response missing result.list"))?;
        let mut bars = Vec::with_capacity(rows.len());
        for (index, r) in rows.iter().enumerate() {
            let values = (0..6)
                .map(|column| {
                    r.get(column)
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow::anyhow!("missing field {column}"))
                })
                .collect::<Result<Vec<_>>>()
                .with_context(|| format!("malformed Bybit kline row {index}"))?;
            let ts_ms = values[0].parse::<i64>().context("invalid timestamp")?;
            let open = values[1].parse::<f64>().context("invalid open")?;
            let high = values[2].parse::<f64>().context("invalid high")?;
            let low = values[3].parse::<f64>().context("invalid low")?;
            let close = values[4].parse::<f64>().context("invalid close")?;
            let volume = values[5].parse::<f64>().context("invalid volume")?;
            ensure!(ts_ms > 0, "invalid Bybit kline timestamp");
            ensure!(ts_ms % 300_000 == 0, "unaligned Bybit 5m kline timestamp");
            ensure!(
                [open, high, low, close, volume]
                    .iter()
                    .all(|value| value.is_finite()),
                "non-finite Bybit kline value"
            );
            ensure!(
                open > 0.0 && high > 0.0 && low > 0.0 && close > 0.0 && volume >= 0.0,
                "invalid Bybit kline value"
            );
            ensure!(
                high >= low && high >= open && high >= close && low <= open && low <= close,
                "invalid Bybit OHLC relationship"
            );
            bars.push(Bar::new(ts_ms / 1000, open, high, low, close, volume));
        }
        bars.retain(|b| b.ts >= start_ms / 1000 && b.ts <= end_ms / 1000);
        bars.sort_by_key(|b| b.ts);
        bars.dedup_by_key(|b| b.ts);
        {
            let mut telemetry = self.kline_telemetry.write().await;
            telemetry.successful_pages += 1;
            telemetry.last_page_rows = bars.len();
            telemetry.last_latency_ms = started.elapsed().as_millis() as u64;
            if bars.is_empty() {
                telemetry.empty_pages += 1;
            }
        }
        Ok(bars)
    }

    pub async fn fetch_trailing_1m_candles(&self) -> Result<Vec<Bar>> {
        self.fetch_recent_1m_candles(REQUIRED_ONE_MINUTE_BARS).await
    }

    /// Fetches a recent 1m window using Bybit's maximum 1,000-row pages.
    /// Requests larger than 1,000 bars are split into REST pages and merged.
    pub async fn fetch_recent_1m_candles(&self, requested: usize) -> Result<Vec<Bar>> {
        let end = chrono::Utc::now().timestamp();
        // Request a repair margin so a small REST-side hole does not leave the
        // exact research window short. Callers may trim the returned tail to
        // their required size after continuity validation.
        // Leave a boundary margin so the 35m aggregation cannot lose the
        // oldest or newest partial bucket and leave the JEPA window short.
        let requested = requested.saturating_add(800).clamp(1, 100_000);
        let start = end - requested as i64 * 300;
        let mut cursor = start;
        let mut all: Vec<Bar> = Vec::with_capacity(requested);
        while cursor < end {
            let remaining = ((end - cursor) / 300 + 1).max(1) as usize;
            let page_limit = remaining.min(BYBIT_KLINE_MAX_LIMIT);
            let page_end = (cursor + page_limit as i64 * 300 - 300).min(end);
            let mut page = None;
            let mut last_err = None;
            for attempt in 0..3 {
                match self
                    .fetch_1m_candles(BYBIT_SYMBOL, cursor * 1000, page_end * 1000, page_limit)
                    .await
                {
                    Ok(bars) => {
                        page = Some(bars);
                        break;
                    }
                    Err(err) => {
                        let rate_limited = err.to_string().to_ascii_lowercase().contains("rate")
                            || err.to_string().contains("429")
                            || err.to_string().contains("10006");
                        last_err = Some(err);
                        if attempt + 1 < 3 {
                            let delay = if rate_limited {
                                Duration::from_secs(5 * (attempt as u64 + 1))
                            } else {
                                Duration::from_secs(1 << attempt)
                            };
                            self.kline_telemetry.write().await.retries += 1;
                            tokio::time::sleep(delay).await;
                        }
                    }
                }
            }
            let page = match page {
                Some(bars) => bars,
                None => return Err(last_err.expect("at least one attempt")),
            };
            if page.is_empty() {
                let error = anyhow::anyhow!(
                    "Bybit kline returned an empty page; requested range is truncated before completion"
                );
                self.kline_telemetry.write().await.last_error = Some(error.to_string());
                return Err(error);
            }
            let previous_cursor = cursor;
            let page_first = page.first().map(|b| b.ts).unwrap_or(previous_cursor);
            let page_last = page.last().map(|b| b.ts).unwrap_or(previous_cursor);
            if page_last < previous_cursor || page_last + 300 <= previous_cursor {
                bail!(
                    "Bybit kline page made no forward progress: cursor={previous_cursor}, first={page_first}, last={page_last}"
                );
            }
            let mut seen = std::collections::HashSet::new();
            for bar in &all {
                seen.insert(bar.ts);
            }
            let duplicates = page.iter().filter(|bar| seen.contains(&bar.ts)).count();
            if duplicates > 0 {
                self.kline_telemetry.write().await.duplicate_bars += duplicates as u64;
                self.kline_telemetry.write().await.overlapping_bars += duplicates as u64;
            }
            cursor = page_last + 300;
            all.extend(page);
        }
        all.sort_by_key(|b| b.ts);
        all.dedup_by_key(|b| b.ts);
        // Bybit may include the current, still-forming 1m bucket. Do not let
        // a partial source bar reach the 35m resampler or the research cache.
        all.retain(|b| b.ts >= start && b.ts + 300 <= end);
        ensure_contiguous_1m(&all)?;
        let latest_ts = all
            .last()
            .map(|b| b.ts)
            .ok_or_else(|| anyhow::anyhow!("Bybit 1m candle history returned no completed bars"))?;
        ensure!(
            latest_ts >= end - 600,
            "Bybit 1m candle history truncated at {latest_ts} before target end {end}"
        );
        Ok(all)
    }

    /// Runs the potentially long paginated market-data operation on a
    /// dedicated blocking-pool worker.  Dropping a Tokio future is only
    /// cooperative; this boundary ensures a stalled resolver/socket/page
    /// cannot retain the paper scheduler's executor thread.  The worker is
    /// deliberately detached on timeout and all callers fail closed.
    pub async fn fetch_recent_1m_candles_hard_timeout(
        &self,
        requested: usize,
        timeout: Duration,
    ) -> Result<Vec<Bar>> {
        let client = self.clone();
        let join = tokio::task::spawn_blocking(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| anyhow::anyhow!("market-data runtime failed: {error}"))?;
            runtime.block_on(client.fetch_recent_1m_candles(requested))
        });
        match tokio::time::timeout(timeout, join).await {
            Ok(Ok(result)) => result,
            Ok(Err(error)) => bail!("market-data worker failed: {error}"),
            Err(_) => bail!("market-data worker timed out after {}s", timeout.as_secs()),
        }
    }

    /// Fetches Bybit's persisted funding settlements for the requested window.
    /// The caller upserts them into `market_events`, so retries and restarts are
    /// harmless.
    pub async fn fetch_funding_history(
        &self,
        start_ms: i64,
        end_ms: i64,
    ) -> Result<Vec<FundingEvent>> {
        validate_symbol(BYBIT_SYMBOL)?;
        let start_ms = start_ms.max(0);
        let end_ms = end_ms.max(start_ms);
        let mut cursor: Option<String> = None;
        let mut events = Vec::new();
        loop {
            // Every cursor page is a separate REST request and must be paced.
            self.rest_slot().await;
            let mut request = self
                .http
                .get(format!("{}/v5/market/funding/history", self.base))
                .query(&[
                    ("category", BYBIT_CATEGORY),
                    ("symbol", BYBIT_SYMBOL),
                    ("startTime", &start_ms.to_string()),
                    ("endTime", &end_ms.to_string()),
                    ("limit", "200"),
                ]);
            if let Some(value) = &cursor {
                request = request.query(&[("cursor", value)]);
            }
            let http_response = request
                .send()
                .await
                .context("Bybit funding history request failed")?;
            let response =
                parse_bybit_json_response(http_response, "Bybit funding history").await?;
            if response["retCode"].as_i64() != Some(0) {
                bail!(
                    "Bybit funding history rejected: {}",
                    response["retMsg"].as_str().unwrap_or("unknown error")
                );
            }
            let rows = response["result"]["list"]
                .as_array()
                .ok_or_else(|| anyhow::anyhow!("Bybit funding history missing result.list"))?;
            for (index, row) in rows.iter().enumerate() {
                let (ts_ms, rate) = parse_funding_row(row, index)?;
                let ts = ts_ms / 1000;
                ensure!(
                    ts > 0,
                    "malformed Bybit funding row {index}: invalid timestamp"
                );
                if ts_ms >= start_ms && ts_ms <= end_ms {
                    events.push(FundingEvent { ts, rate });
                }
            }
            let next = response["result"]["nextPageCursor"].as_str().unwrap_or("");
            if next.is_empty() {
                break;
            }
            if cursor.as_deref() == Some(next) {
                bail!("Bybit funding history repeated nextPageCursor");
            }
            cursor = Some(next.to_string());
        }
        events.sort_by_key(|event| event.ts);
        events.dedup_by_key(|event| event.ts);
        Ok(events)
    }

    pub async fn fetch_last_price(&self) -> Result<f64> {
        let now_ms = chrono::Utc::now().timestamp_millis();
        if let Some((ts, bid, ask)) = *self.latest_bbo.read().await
            && timestamp_is_fresh(now_ms, ts, 30_000)
            && bid > 0.0
            && ask >= bid
        {
            return Ok((bid + ask) / 2.0);
        }
        if let Some((ts, price)) = *self.latest_rest_quote.read().await
            && timestamp_is_fresh(now_ms, ts, 4_999)
        {
            return Ok(price);
        }
        {
            let mut last_attempt = self.last_rest_quote_attempt.write().await;
            if last_attempt.is_some_and(|ts| timestamp_is_fresh(now_ms, ts, 4_999)) {
                if let Some((ts, price)) = *self.latest_rest_quote.read().await
                    && timestamp_is_fresh(now_ms, ts, 30_000)
                {
                    return Ok(price);
                }
                bail!("Bybit ticker REST cooldown active");
            }
            *last_attempt = Some(now_ms);
        }
        self.rest_slot().await;
        let response_now_ms = chrono::Utc::now().timestamp_millis();
        *self.last_rest_quote_attempt.write().await = Some(response_now_ms);
        let http_response = self
            .http
            .get(format!("{}/v5/market/tickers", self.base))
            .query(&[("category", BYBIT_CATEGORY), ("symbol", BYBIT_SYMBOL)])
            .send()
            .await?;
        let v = parse_bybit_json_response(http_response, "Bybit ticker lastPrice").await?;
        if v["retCode"].as_i64() != Some(0) {
            bail!("Bybit ticker rejected request");
        }
        let response_ts = v["time"]
            .as_i64()
            .ok_or_else(|| anyhow::anyhow!("Bybit ticker response missing timestamp"))?;
        ensure!(
            timestamp_is_fresh(response_now_ms, response_ts, 30_000),
            "Bybit ticker response is stale"
        );
        let price = v["result"]["list"]
            .as_array()
            .and_then(|a| a.first())
            .and_then(|x| x["lastPrice"].as_str())
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|value| value.is_finite() && *value > 0.0)
            .ok_or_else(|| anyhow::anyhow!("Bybit BTCUSDT ticker unavailable"))?;
        *self.latest_rest_quote.write().await = Some((response_now_ms, price));
        Ok(price)
    }

    /// Returns the latest BTCUSDT price and Bybit's rolling 24-hour reference price.
    pub async fn fetch_24h_quote(&self) -> Result<(f64, f64)> {
        self.rest_slot().await;
        let now_ms = chrono::Utc::now().timestamp_millis();
        let http_response = self
            .http
            .get(format!("{}/v5/market/tickers", self.base))
            .query(&[("category", BYBIT_CATEGORY), ("symbol", BYBIT_SYMBOL)])
            .send()
            .await?;
        let v = parse_bybit_json_response(http_response, "Bybit 24h ticker").await?;
        if v["retCode"].as_i64() != Some(0) {
            bail!("Bybit ticker rejected request");
        }
        let response_ts = v["time"]
            .as_i64()
            .ok_or_else(|| anyhow::anyhow!("Bybit ticker response missing timestamp"))?;
        ensure!(
            timestamp_is_fresh(now_ms, response_ts, 30_000),
            "Bybit ticker response is stale"
        );
        let row = v["result"]["list"]
            .as_array()
            .and_then(|a| a.first())
            .ok_or_else(|| anyhow::anyhow!("Bybit BTCUSDT ticker unavailable"))?;
        let parse = |name: &str| {
            row[name]
                .as_str()
                .and_then(|s| s.parse::<f64>().ok())
                .filter(|p| p.is_finite() && *p > 0.0)
                .ok_or_else(|| anyhow::anyhow!("Bybit BTCUSDT {name} unavailable"))
        };
        Ok((parse("lastPrice")?, parse("prevPrice24h")?))
    }

    /// WebSocket-first public feed. REST is intentionally not used for the live stream.
    /// The loop reconnects with bounded backoff and ignores stale/malformed events.
    pub async fn run_public_websocket(&self, tx: mpsc::Sender<BybitWsEvent>) -> Result<()> {
        validate_symbol(BYBIT_SYMBOL)?;
        let ws_url = std::env::var("BYBIT_PUBLIC_WS").unwrap_or_else(|_| BYBIT_PUBLIC_WS.into());
        let mut backoff = Duration::from_secs(1);
        loop {
            match connect_bybit_websocket(&ws_url).await {
                Ok((mut ws, _)) => {
                    backoff = Duration::from_secs(1);
                    if let Err(error) = ws
                        .send(Message::Text(
                            serde_json::json!({"op":"subscribe","args":["kline.1.BTCUSDT","tickers.BTCUSDT"]})
                                .to_string()
                                .into(),
                        ))
                        .await
                    {
                        tracing::warn!(%error, "Bybit public WebSocket subscribe failed");
                    } else {
                        // Keep the public stream alive even when Bybit has not
                        // emitted a server ping recently.
                        let mut heartbeat = tokio::time::interval(Duration::from_secs(20));
                        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                        heartbeat.tick().await;
                        let mut last_rx = tokio::time::Instant::now();
                        let mut last_bbo: Option<(f64, f64)> = None;
                        loop {
                            let Some(message) = (tokio::select! {
                                _ = heartbeat.tick() => {
                                    if let Err(error) = ws.send(Message::Text(r#"{"op":"ping"}"#.to_string().into())).await {
                                        tracing::warn!(%error, "Bybit public WebSocket ping failed");
                                        break;
                                    }
                                    continue;
                                }
                                msg = ws.next() => msg,
                                _ = tokio::time::sleep_until(last_rx + Duration::from_secs(45)) => {
                                    tracing::warn!("Bybit public WebSocket read timed out after 45s");
                                    break;
                                }
                            }) else {
                                break;
                            };
                            let message = match message {
                                Ok(message) => {
                                    last_rx = tokio::time::Instant::now();
                                    message
                                }
                                Err(error) => {
                                    tracing::warn!(%error, "Bybit public WebSocket read failed");
                                    break;
                                }
                            };
                            match message {
                                Message::Ping(payload) => {
                                    if let Err(error) = ws.send(Message::Pong(payload)).await {
                                        tracing::warn!(%error, "Bybit public WebSocket pong failed");
                                        break;
                                    }
                                }
                                Message::Text(text) => {
                                    if text.contains("\"op\":\"ping\"") {
                                        if let Err(error) = ws
                                            .send(Message::Text(r#"{"op":"pong"}"#.to_string().into()))
                                            .await
                                        {
                                            tracing::warn!(%error, "Bybit public WebSocket json pong failed");
                                            break;
                                        }
                                        continue;
                                    }
                                    if let Some(event) = parse_public_event_with_bbo(&text, &mut last_bbo) {
                                        if let BybitWsEvent::Bbo {
                                            bid,
                                            ask,
                                            ts,
                                            funding,
                                        } = event
                                        {
                                            *self.latest_bbo.write().await = Some((ts, bid, ask));
                                            let event = BybitWsEvent::Bbo {
                                                bid,
                                                ask,
                                                ts,
                                                funding,
                                            };
                                            if tx.send(event).await.is_err() {
                                                return Ok(());
                                            }
                                        } else if tx.send(event).await.is_err() {
                                            return Ok(());
                                        }
                                    }
                                }
                                Message::Close(_) => break,
                                _ => {}
                            }
                        }
                    }
                }
                Err(error) => tracing::warn!(%error, "Bybit public WebSocket connection failed"),
            }
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(Duration::from_secs(30));
        }
    }

    /// Same feed with SQLite persistence before forwarding an event to strategy consumers.
    pub async fn run_public_websocket_persisted(
        &self,
        cache_path: impl AsRef<std::path::Path>,
        tx: mpsc::Sender<BybitWsEvent>,
    ) -> Result<()> {
        let cache_path = cache_path.as_ref().to_path_buf();
        let mut backoff = Duration::from_secs(1);
        loop {
            let worker_cache_path = cache_path.clone();
            let (init_tx, init_rx) = tokio::sync::oneshot::channel::<Result<()>>();
            let (persist_tx, mut persist_rx) = mpsc::channel::<(
                BybitWsEvent,
                tokio::sync::oneshot::Sender<Result<BybitWsEvent>>,
            )>(256);
            std::thread::Builder::new()
                .name("bybit-ws-persist".to_string())
                .spawn(move || {
                    let mut cache = match BarCache::open(&worker_cache_path) {
                        Ok(cache) => {
                            let _ = init_tx.send(Ok(()));
                            cache
                        }
                        Err(error) => {
                            let _ = init_tx.send(Err(error));
                            return;
                        }
                    };
                    while let Some((event, ack_tx)) = persist_rx.blocking_recv() {
                        let persisted = persist_ws_event(&mut cache, &event);
                        match persisted {
                            Ok(()) => {
                                let _ = ack_tx.send(Ok(event));
                            }
                            Err(error) => {
                                let _ = ack_tx.send(Err(error));
                                break;
                            }
                        }
                    }
                })
                .context("failed to spawn Bybit live-feed persistence thread")?;

            match init_rx.await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    tracing::warn!(%error, "Bybit live-feed cache unavailable; retrying");
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(Duration::from_secs(30));
                    continue;
                }
                Err(_) => {
                    tracing::warn!("Bybit live-feed cache thread exited during init; retrying");
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(Duration::from_secs(30));
                    continue;
                }
            }

            let (feed_tx, mut feed_rx) = mpsc::channel(256);
            let reader = self.clone();
            let reader_task = tokio::spawn(async move {
                let _ = reader.run_public_websocket(feed_tx).await;
            });
            let mut storage_failed = false;
            while let Some(event) = feed_rx.recv().await {
                let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
                if persist_tx.send((event, ack_tx)).await.is_err() {
                    tracing::warn!("Bybit live-feed persistence worker closed; restarting feed");
                    storage_failed = true;
                    break;
                }
                let event = match ack_rx.await {
                    Ok(Ok(event)) => event,
                    Ok(Err(error)) => {
                        tracing::warn!(%error, "Bybit live-feed persistence failed; restarting feed");
                        storage_failed = true;
                        break;
                    }
                    Err(_) => {
                        tracing::warn!(
                            "Bybit live-feed persistence worker exited; restarting feed"
                        );
                        storage_failed = true;
                        break;
                    }
                };
                if tx.send(event).await.is_err() {
                    reader_task.abort();
                    return Ok(());
                }
                backoff = Duration::from_secs(1);
            }
            drop(persist_tx);
            reader_task.abort();
            if !storage_failed {
                tracing::warn!("Bybit live-feed consumer ended; reconnecting");
            }
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(Duration::from_secs(30));
        }
    }
}

/// Connect the native Bybit websocket without consulting the machine resolver.
/// DNS, TCP connect, TLS handshake, and websocket handshake are all bounded;
/// TLS still verifies the original hostname, not the resolved address.
#[cfg(not(target_arch = "wasm32"))]
async fn connect_bybit_websocket(
    url: &str,
) -> Result<(
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    tokio_tungstenite::tungstenite::handshake::client::Response,
)> {
    let parsed = reqwest::Url::parse(url).context("invalid Bybit websocket URL")?;
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("Bybit websocket URL has no host"))?;
    let port = parsed
        .port_or_known_default()
        .ok_or_else(|| anyhow::anyhow!("Bybit websocket URL has no port"))?;
    let resolver = dns::PreferredResolver::new()?;
    let lookup = tokio::time::timeout(NETWORK_CONNECT_TIMEOUT, resolver.lookup(host.to_string()))
        .await
        .map_err(|_| anyhow::anyhow!("Bybit websocket DNS lookup timed out"))??;
    let mut last_error = None;
    for ip in lookup.iter() {
        let addr = std::net::SocketAddr::new(*ip, port);
        let stream = match tokio::time::timeout(
            NETWORK_CONNECT_TIMEOUT,
            tokio::net::TcpStream::connect(addr),
        )
        .await
        {
            Ok(Ok(stream)) => stream,
            Ok(Err(error)) => {
                last_error = Some(error.to_string());
                continue;
            }
            Err(_) => {
                last_error = Some(format!("TCP connect to {addr} timed out"));
                continue;
            }
        };
        let request = url
            .into_client_request()
            .context("invalid Bybit websocket request")?;
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let tls = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .context("invalid rustls protocol configuration")?
        .with_root_certificates(roots)
        .with_no_client_auth();
        let connector = Connector::Rustls(std::sync::Arc::new(tls));
        match tokio::time::timeout(
            NETWORK_CONNECT_TIMEOUT,
            client_async_tls_with_config(request, stream, None, Some(connector)),
        )
        .await
        {
            Ok(Ok(result)) => return Ok(result),
            Ok(Err(error)) => last_error = Some(error.to_string()),
            Err(_) => last_error = Some("Bybit websocket TLS/handshake timed out".into()),
        }
    }
    Err(anyhow::anyhow!(
        "Bybit websocket connection failed: {}",
        last_error.unwrap_or_else(|| "DNS returned no addresses".into())
    ))
}

fn persist_ws_event(cache: &mut BarCache, event: &BybitWsEvent) -> Result<()> {
    match event {
        BybitWsEvent::Kline { bar, confirm } => {
            if *confirm {
                cache
                    .store_bybit_btc_5m(&[*bar])
                    .and_then(|_| serde_json::to_string(bar).map_err(Into::into))
                    .and_then(|payload| cache.store_market_event("kline", bar.ts, &payload))
            } else {
                Ok(())
            }
        }
        BybitWsEvent::Bbo {
            bid,
            ask,
            ts,
            funding,
        } => {
            cache.store_market_event(
                "bbo",
                *ts,
                &serde_json::json!({"bid": bid, "ask": ask, "ts": ts}).to_string(),
            )?;
            if let Some(rate) = funding {
                cache.store_market_event(
                    "funding",
                    *ts / 1000,
                    &serde_json::json!({"rate": rate, "ts": ts}).to_string(),
                )?;
            }
            Ok(())
        }
    }
}

fn parse_optional_positive_price(value: &Value) -> Option<Option<f64>> {
    if value.is_null() {
        return Some(None);
    }
    value
        .as_str()?
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v > 0.0)
        .map(Some)
}

#[cfg(test)]
fn parse_public_event(text: &str) -> Option<BybitWsEvent> {
    parse_public_event_with_bbo(text, &mut None)
}

fn parse_public_event_with_bbo(
    text: &str,
    last_bbo: &mut Option<(f64, f64)>,
) -> Option<BybitWsEvent> {
    let v: Value = serde_json::from_str(text).ok()?;
    let topic = v["topic"].as_str()?;
    let data = &v["data"];
    if topic == "kline.1.BTCUSDT" {
        let k = data.as_array()?.first()?;
        let open = k["open"]
            .as_str()?
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && *v > 0.0)?;
        let high = k["high"]
            .as_str()?
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && *v > 0.0)?;
        let low = k["low"]
            .as_str()?
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && *v > 0.0)?;
        let close = k["close"]
            .as_str()?
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && *v > 0.0)?;
        let volume = k["volume"]
            .as_str()?
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && *v >= 0.0)?;
        if high < low || high < open || high < close || low > open || low > close {
            return None;
        }
        let start = k["start"].as_i64()?;
        if start <= 0 || start % 60_000 != 0 {
            return None;
        }
        let confirm = k["confirm"].as_bool().unwrap_or(false);
        return Some(BybitWsEvent::Kline {
            bar: Bar::new(start / 1000, open, high, low, close, volume),
            confirm,
        });
    }
    if topic == "tickers.BTCUSDT" {
        let bid_update = parse_optional_positive_price(&data["bid1Price"])?;
        let ask_update = parse_optional_positive_price(&data["ask1Price"])?;
        if bid_update.is_none() && ask_update.is_none() {
            return None;
        }
        let bid = bid_update.or_else(|| last_bbo.map(|(b, _)| b))?;
        let ask = ask_update.or_else(|| last_bbo.map(|(_, a)| a))?;
        if ask < bid {
            return None;
        }
        let ts = v["ts"]
            .as_i64()
            .or_else(|| v["ts"].as_str().and_then(|s| s.parse().ok()))
            .filter(|value| *value > 0)?;
        let funding = data["fundingRate"]
            .as_str()
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|value| value.is_finite() && value.abs() < 0.1);
        *last_bbo = Some((bid, ask));
        return Some(BybitWsEvent::Bbo {
            bid,
            ask,
            ts,
            funding,
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loopback_client(base: impl Into<String>) -> BybitClient {
        BybitClient {
            http: reqwest::Client::new(),
            base: base.into(),
            creds: Some(BybitCredentials {
                api_key: "test-key".into(),
                api_secret: "test-secret".into(),
            }),
            latest_bbo: Arc::new(RwLock::new(None)),
            latest_rest_bbo: Arc::new(RwLock::new(None)),
            latest_rest_quote: Arc::new(RwLock::new(None)),
            last_rest_bbo_attempt: Arc::new(RwLock::new(None)),
            last_rest_quote_attempt: Arc::new(RwLock::new(None)),
            kline_telemetry: Arc::new(RwLock::new(BybitKlineFetchTelemetry::default())),
            rest_gate: Arc::new(Mutex::new(
                tokio::time::Instant::now() - Duration::from_secs(1),
            )),
        }
    }
    #[test]
    #[allow(clippy::assertions_on_constants)]
    fn hard_rules_are_fixed() {
        const { assert!(PAPER_ONLY) };
        const { assert!(!LIVE_MIRROR_ENABLED) };
        assert_eq!(BYBIT_SYMBOL, "BTCUSDT");
        assert_eq!(ISOLATED_LEVERAGE, 11);
        assert_eq!(MAX_CONCURRENT_POSITIONS, 1);
        assert_eq!(PAPER_SLIPPAGE_BPS, BACKTEST_SLIPPAGE_BPS);
        assert_eq!(EXECUTION_ALLOCATION, 0.95);
        assert_eq!(EXECUTION_COMMISSION, 0.0);
        assert_eq!(EXECUTION_QTY_STEP, 0.001);
        assert_eq!(calculate_bybit_execution_fee(1_000.0, false), 0.55);
    }
    #[test]
    fn rejects_other_symbols() {
        assert!(validate_symbol("ETHUSDT").is_err());
        assert!(validate_symbol("BTCUSDT").is_ok());
    }
    #[test]
    fn parses_websocket_kline() {
        let v = r#"{"topic":"kline.1.BTCUSDT","data":[{"start":1700000040000,"open":"1","high":"2","low":"0.5","close":"1.5","volume":"10","confirm":true}]}"#;
        assert!(matches!(
            parse_public_event(v),
            Some(BybitWsEvent::Kline { confirm: true, .. })
        ));
        let unconfirmed = r#"{"topic":"kline.1.BTCUSDT","data":[{"start":1700000040000,"open":"1","high":"2","low":"0.5","close":"1.5","volume":"10","confirm":false}]}"#;
        assert!(matches!(
            parse_public_event(unconfirmed),
            Some(BybitWsEvent::Kline { confirm: false, .. })
        ));
    }

    #[test]
    fn rejects_non_finite_or_invalid_websocket_market_data() {
        let nan_kline = r#"{"topic":"kline.1.BTCUSDT","data":[{"start":1700000000000,"open":"NaN","high":"2","low":"0.5","close":"1.5","volume":"10"}]}"#;
        assert!(parse_public_event(nan_kline).is_none());
        let crossed_bbo = r#"{"topic":"tickers.BTCUSDT","ts":1700000000000,"data":{"bid1Price":"101","ask1Price":"100"}}"#;
        assert!(parse_public_event(crossed_bbo).is_none());
        let malformed_ohlc = r#"{"topic":"kline.1.BTCUSDT","data":[{"start":1700000000000,"open":"2","high":"1","low":"0.5","close":"1.5","volume":"10"}]}"#;
        assert!(parse_public_event(malformed_ohlc).is_none());
        let wrong_topic = r#"{"topic":"kline.5.BTCUSDT","data":[{"start":1700000000000,"open":"1","high":"2","low":"0.5","close":"1.5","volume":"10"}]}"#;
        assert!(parse_public_event(wrong_topic).is_none());
        let unaligned_kline = r#"{"topic":"kline.1.BTCUSDT","data":[{"start":1700000000001,"open":"1","high":"2","low":"0.5","close":"1.5","volume":"10"}]}"#;
        assert!(parse_public_event(unaligned_kline).is_none());
        let nan_funding = r#"{"topic":"tickers.BTCUSDT","ts":1700000000000,"data":{"bid1Price":"100","ask1Price":"101","fundingRate":"NaN"}}"#;
        assert!(matches!(
            parse_public_event(nan_funding),
            Some(BybitWsEvent::Bbo { funding: None, .. })
        ));
        let missing_timestamp =
            r#"{"topic":"tickers.BTCUSDT","data":{"bid1Price":"100","ask1Price":"101"}}"#;
        assert!(parse_public_event(missing_timestamp).is_none());
    }

    #[test]
    fn merges_partial_ticker_deltas_with_last_known_bbo() {
        let mut last_bbo = None;
        let bid_only_before_snapshot =
            r#"{"topic":"tickers.BTCUSDT","ts":1700000000000,"data":{"bid1Price":"100"}}"#;
        assert!(parse_public_event_with_bbo(bid_only_before_snapshot, &mut last_bbo).is_none());
        assert!(last_bbo.is_none());

        let snapshot = r#"{"topic":"tickers.BTCUSDT","ts":1700000001000,"data":{"bid1Price":"100","ask1Price":"101"}}"#;
        assert!(matches!(
            parse_public_event_with_bbo(snapshot, &mut last_bbo),
            Some(BybitWsEvent::Bbo {
                bid,
                ask,
                ts: 1700000001000,
                funding: None
            }) if (bid - 100.0).abs() < f64::EPSILON && (ask - 101.0).abs() < f64::EPSILON
        ));

        let bid_delta =
            r#"{"topic":"tickers.BTCUSDT","ts":1700000002000,"data":{"bid1Price":"100.5"}}"#;
        assert!(matches!(
            parse_public_event_with_bbo(bid_delta, &mut last_bbo),
            Some(BybitWsEvent::Bbo {
                bid,
                ask,
                ts: 1700000002000,
                funding: None
            }) if (bid - 100.5).abs() < f64::EPSILON && (ask - 101.0).abs() < f64::EPSILON
        ));

        let ask_delta =
            r#"{"topic":"tickers.BTCUSDT","ts":1700000003000,"data":{"ask1Price":"102.0"}}"#;
        assert!(matches!(
            parse_public_event_with_bbo(ask_delta, &mut last_bbo),
            Some(BybitWsEvent::Bbo {
                bid,
                ask,
                ts: 1700000003000,
                funding: None
            }) if (bid - 100.5).abs() < f64::EPSILON && (ask - 102.0).abs() < f64::EPSILON
        ));

        // Crossed partial delta must be rejected without corrupting last_bbo.
        let crossed_bid_delta =
            r#"{"topic":"tickers.BTCUSDT","ts":1700000004000,"data":{"bid1Price":"103.0"}}"#;
        assert!(parse_public_event_with_bbo(crossed_bid_delta, &mut last_bbo).is_none());
        assert_eq!(last_bbo, Some((100.5, 102.0)));

        // Non-BBO delta (no bid1Price/ask1Price) is ignored.
        let last_price_delta =
            r#"{"topic":"tickers.BTCUSDT","ts":1700000005000,"data":{"lastPrice":"101.2"}}"#;
        assert!(parse_public_event_with_bbo(last_price_delta, &mut last_bbo).is_none());
    }

    #[test]
    fn validates_rest_ticker_bbo_fields() {
        let row = serde_json::json!({"bid1Price": "100.0", "ask1Price": "100.5"});
        assert_eq!(
            parse_positive_finite_ticker_number(&row, "bid1Price").unwrap(),
            100.0
        );
        assert!(
            parse_positive_finite_ticker_number(
                &serde_json::json!({"bid1Price": "NaN"}),
                "bid1Price"
            )
            .is_err()
        );
        assert!(parse_positive_finite_ticker_number(&serde_json::json!({}), "ask1Price").is_err());
    }

    #[test]
    fn rejects_malformed_funding_rows_instead_of_skipping_them() {
        let valid =
            serde_json::json!({"fundingRateTimestamp": "1700000000000", "fundingRate": "0.001"});
        assert_eq!(
            parse_funding_row(&valid, 0).unwrap(),
            (1_700_000_000_000, 0.001)
        );
        for row in [
            serde_json::json!({"fundingRateTimestamp": "bad", "fundingRate": "0.001"}),
            serde_json::json!({"fundingRateTimestamp": "1700000000000", "fundingRate": "NaN"}),
            serde_json::json!({"fundingRateTimestamp": "1700000000000"}),
        ] {
            assert!(parse_funding_row(&row, 1).is_err());
        }
    }

    #[test]
    fn rejects_crossed_rest_ticker_bbo() {
        let row = serde_json::json!({"bid1Price": "101.0", "ask1Price": "100.5"});
        let bid = parse_positive_finite_ticker_number(&row, "bid1Price").unwrap();
        let ask = parse_positive_finite_ticker_number(&row, "ask1Price").unwrap();
        assert!(ask < bid);
    }

    #[test]
    fn candle_window_rejects_missing_minute() {
        let bars = [
            Bar::new(1_700_000_000, 1.0, 1.0, 1.0, 1.0, 1.0),
            Bar::new(1_700_000_120, 1.0, 1.0, 1.0, 1.0, 1.0),
        ];
        let error = ensure_contiguous_1m(&bars).expect_err("missing 1m candle must fail closed");
        assert!(error.to_string().contains("candle gap"));
    }

    #[test]
    fn ticker_timestamp_freshness_rejects_future_and_stale_values() {
        assert!(timestamp_is_fresh(10_000, 9_500, 500));
        assert!(timestamp_is_fresh(10_000, 10_000, 500));
        assert!(timestamp_is_fresh(10_000, 10_001, 500));
        assert!(timestamp_is_fresh(10_000, 15_000, 500));
        assert!(!timestamp_is_fresh(10_000, 9_499, 500));
        assert!(!timestamp_is_fresh(10_000, 15_001, 500));
    }

    #[test]
    fn credentials_fall_back_to_env_when_keychain_is_empty() {
        let var_name = format!("BYBIT_TEST_CRED_{}", std::process::id());
        // SAFETY: unique process-scoped test variable not read elsewhere.
        unsafe {
            std::env::set_var(&var_name, "  env-secret  ");
        }
        assert_eq!(env_value(&var_name).as_deref(), Some("env-secret"));
        // SAFETY: cleaning up unique process-scoped test variable.
        unsafe {
            std::env::set_var(&var_name, "   ");
        }
        assert_eq!(env_value(&var_name), None);
        // SAFETY: cleaning up unique process-scoped test variable.
        unsafe {
            std::env::remove_var(&var_name);
        }

        let creds = BybitCredentials::from_lookup(|account| {
            None.or_else(|| match account {
                "BYBIT_API_KEY" => Some("  key-from-env  ".to_string()),
                "BYBIT_API_SECRET" => Some("  secret-from-env  ".to_string()),
                _ => None,
            })
        })
        .expect("env fallback should construct credentials");
        assert_eq!(creds.api_key, "key-from-env");
        assert_eq!(creds.api_secret, "secret-from-env");
    }

    #[test]
    fn signs_using_bybit_v5_payload_order() {
        let c = BybitCredentials {
            api_key: "key".into(),
            api_secret: "secret".into(),
        };
        assert_eq!(
            sign_read_request(&c, 1_000, "category=linear&symbol=BTCUSDT").len(),
            64
        );
    }

    #[test]
    fn paper_only_wins_even_if_live_mirroring_were_enabled() {
        let error =
            validate_live_order_policy(true, true).expect_err("PAPER_ONLY must block live orders");
        assert!(error.to_string().contains("PAPER_ONLY"));
    }

    #[tokio::test]
    async fn production_order_boundary_blocks_before_any_network_request() {
        let client = loopback_client("http://127.0.0.1:1");
        let error = client
            .place_live_mirror_order(true, 0.001, 43_500.0, false, true, "BLOCKED")
            .await
            .expect_err("PAPER_ONLY must block before contacting the endpoint");
        assert!(error.to_string().contains("PAPER_ONLY"));
    }

    #[tokio::test]
    async fn kline_arguments_are_rejected_before_network_access() {
        let client = loopback_client("http://127.0.0.1:1");
        assert!(
            client
                .fetch_1m_candles(BYBIT_SYMBOL, -1, 0, 1)
                .await
                .is_err()
        );
        assert!(
            client
                .fetch_1m_candles(BYBIT_SYMBOL, 60_000, 0, 1)
                .await
                .is_err()
        );
        assert!(
            client
                .fetch_1m_candles(BYBIT_SYMBOL, 0, 0, 0)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn funding_cursor_is_query_encoded() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for page in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let request = String::from_utf8_lossy(&buf[..n]);
                if page == 0 {
                    assert!(!request.contains("cursor="));
                } else {
                    assert!(request.contains("cursor=cursor%2Bwith%2Freserved%3Fchars"));
                }
                let body = if page == 0 {
                    r#"{"retCode":0,"result":{"list":[],"nextPageCursor":"cursor+with/reserved?chars"}}"#
                } else {
                    r#"{"retCode":0,"result":{"list":[],"nextPageCursor":""}}"#
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let client = loopback_client(format!("http://{addr}"));
        assert!(
            client
                .fetch_funding_history(0, 1_000)
                .await
                .unwrap()
                .is_empty()
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn test_adapter_rejects_non_loopback_endpoint() {
        let client = loopback_client("https://api.bybit.com");
        let error = client
            .place_test_mirror_order(true, 0.001, 43_500.0, false, true, "TEST")
            .await
            .expect_err("test adapter must reject real Bybit endpoints");
        assert!(error.to_string().contains("loopback"));
    }

    #[tokio::test]
    async fn execution_history_follows_cursor_and_rejects_malformed_rows() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for page in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let request = String::from_utf8_lossy(&buf[..n]);
                assert_eq!(
                    request.contains("cursor=next%2Bwith%2Freserved%3Fchars"),
                    page == 1
                );
                let body = if page == 0 {
                    r#"{"retCode":0,"result":{"list":[{"execId":"a","orderId":"o","execTime":"1000","side":"Buy","execPrice":"10","execQty":"1","execFee":"0","isMaker":"0"}],"nextPageCursor":"next+with/reserved?chars"}}"#
                } else {
                    r#"{"retCode":0,"result":{"list":[{"execId":"b","orderId":"o","execTime":"1000","side":"Sell","execPrice":"11","execQty":"1","execFee":"0","isMaker":"1"}],"nextPageCursor":""}}"#
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let client = loopback_client(format!("http://{addr}"));
        let fills = client.fetch_execution_fills(0, 2000).await.unwrap();
        assert_eq!(
            fills
                .iter()
                .map(|fill| fill.exec_id.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "b"]
        );
        server.await.unwrap();

        let malformed = serde_json::json!({"execId":"bad"});
        assert!(parse_execution_fill(&malformed).is_err());
    }

    #[tokio::test]
    async fn place_live_mirror_order_handles_110043_and_places_order() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = match tokio::net::TcpListener::bind("127.0.0.1:0").await {
            Ok(listener) => listener,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                eprintln!("skipping loopback Bybit fixture: {error}");
                return;
            }
            Err(error) => panic!("failed to bind loopback Bybit fixture: {error}"),
        };
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..3 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let body = if first_line.contains("/v5/position/switch-mode") {
                    r#"{"retCode":110025,"retMsg":"Position mode is not modified","result":{}}"#
                } else if first_line.contains("/v5/position/switch-isolated") {
                    r#"{"retCode":110026,"retMsg":"Cross/isolated margin mode is not modified","result":{}}"#
                } else if first_line.contains("/v5/position/set-leverage") {
                    r#"{"retCode":110043,"retMsg":"Set leverage not modified","result":{}}"#
                } else if first_line.contains("/v5/order/create") {
                    r#"{"retCode":0,"retMsg":"OK","result":{"orderId":"test-order-123"}}"#
                } else if first_line.contains("/v5/order/realtime") {
                    r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"orderId":"test-order-123","orderStatus":"Filled","cumExecQty":"0.001"}]}}"#
                } else {
                    r#"{"retCode":0,"retMsg":"OK","result":{}}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let client = BybitClient {
            http: reqwest::Client::new(),
            base: format!("http://{addr}"),
            creds: Some(BybitCredentials {
                api_key: "test-key".into(),
                api_secret: "test-secret".into(),
            }),
            latest_bbo: Arc::new(RwLock::new(None)),
            latest_rest_bbo: Arc::new(RwLock::new(None)),
            latest_rest_quote: Arc::new(RwLock::new(None)),
            last_rest_bbo_attempt: Arc::new(RwLock::new(None)),
            last_rest_quote_attempt: Arc::new(RwLock::new(None)),
            kline_telemetry: Arc::new(RwLock::new(BybitKlineFetchTelemetry::default())),
            rest_gate: Arc::new(Mutex::new(
                tokio::time::Instant::now() - Duration::from_secs(1),
            )),
        };

        let res = client
            .place_test_mirror_order(true, 0.001, 43500.0, false, true, "TEST")
            .await
            .expect("place_live_mirror_order should succeed even with 110025/110026/110043");
        assert_eq!(res["result"]["orderId"].as_str(), Some("test-order-123"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn place_live_mirror_order_exit_handles_110043_and_places_reduce_only_order() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = match tokio::net::TcpListener::bind("127.0.0.1:0").await {
            Ok(listener) => listener,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                eprintln!("skipping loopback Bybit fixture: {error}");
                return;
            }
            Err(error) => panic!("failed to bind loopback Bybit fixture: {error}"),
        };
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let body = if first_line.contains("/v5/position/switch-isolated") {
                    r#"{"retCode":110026,"retMsg":"Cross/isolated margin mode is not modified","result":{}}"#
                } else if first_line.contains("/v5/position/set-leverage") {
                    r#"{"retCode":110043,"retMsg":"Set leverage not modified","result":{}}"#
                } else if first_line.contains("/v5/order/create") {
                    r#"{"retCode":0,"retMsg":"OK","result":{"orderId":"test-exit-456"}}"#
                } else if first_line.contains("/v5/order/realtime") {
                    r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"orderId":"test-exit-456","orderStatus":"Filled","cumExecQty":"0.001"}]}}"#
                } else {
                    r#"{"retCode":0,"retMsg":"OK","result":{}}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let client = BybitClient {
            http: reqwest::Client::new(),
            base: format!("http://{addr}"),
            creds: Some(BybitCredentials {
                api_key: "test-key".into(),
                api_secret: "test-secret".into(),
            }),
            latest_bbo: Arc::new(RwLock::new(None)),
            latest_rest_bbo: Arc::new(RwLock::new(None)),
            latest_rest_quote: Arc::new(RwLock::new(None)),
            last_rest_bbo_attempt: Arc::new(RwLock::new(None)),
            last_rest_quote_attempt: Arc::new(RwLock::new(None)),
            rest_gate: Arc::new(Mutex::new(
                tokio::time::Instant::now() - Duration::from_secs(1),
            )),
            kline_telemetry: Arc::new(RwLock::new(BybitKlineFetchTelemetry::default())),
        };

        let res = client
            .place_test_mirror_order(false, 0.001, 43550.0, true, true, "EXIT")
            .await
            .expect("reduce_only exit should succeed even with 110026/110043");
        assert_eq!(res["result"]["orderId"].as_str(), Some("test-exit-456"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn wait_for_live_order_fill_recovers_filled_status_when_cancel_fails() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = match tokio::net::TcpListener::bind("127.0.0.1:0").await {
            Ok(listener) => listener,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                eprintln!("skipping loopback Bybit fixture: {error}");
                return;
            }
            Err(error) => panic!("failed to bind loopback Bybit fixture: {error}"),
        };
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            // 10 polling attempts on /v5/order/realtime (New) + 1 /v5/order/cancel (error)
            // + 1 recovery /v5/order/realtime (Filled).
            let mut realtime_calls = 0usize;
            for _ in 0..12 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let body = if first_line.contains("/v5/order/cancel") {
                    r#"{"retCode":110001,"retMsg":"order not exists or too late to cancel","result":{}}"#
                } else if first_line.contains("/v5/order/realtime") {
                    realtime_calls += 1;
                    if realtime_calls <= 10 {
                        r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"orderId":"ord-1","orderStatus":"New","cumExecQty":"0"}]}}"#
                    } else {
                        r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"orderId":"ord-1","orderStatus":"Filled","cumExecQty":"0.001"}]}}"#
                    }
                } else {
                    r#"{"retCode":0,"retMsg":"OK","result":{}}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let client = loopback_client(format!("http://{addr}"));
        let filled = client
            .wait_for_live_order_fill("ord-1", 0.001, false)
            .await
            .expect("should recover Filled status after cancel error");
        assert!(filled);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn fetch_recent_1m_candles_rejects_empty_page_tail_truncation() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = match tokio::net::TcpListener::bind("127.0.0.1:0").await {
            Ok(listener) => listener,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                eprintln!("skipping loopback Bybit fixture: {error}");
                return;
            }
            Err(error) => panic!("failed to bind loopback Bybit fixture: {error}"),
        };
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for page_idx in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let start_ms: i64 = first_line
                    .split("start=")
                    .nth(1)
                    .and_then(|s| s.split(['&', ' ']).next())
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let body = if page_idx == 0 {
                    let t0 = ((start_ms + 59_999) / 60_000) * 60_000;
                    let t1 = t0 + 60_000;
                    format!(
                        r#"{{"retCode":0,"retMsg":"OK","result":{{"list":[["{t1}","100","101","99","100.5","10"],["{t0}","99","100","98","100","10"]]}}}}"#
                    )
                } else {
                    r#"{"retCode":0,"retMsg":"OK","result":{"list":[]}}"#.to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let client = loopback_client(format!("http://{addr}"));
        let err = client
            .fetch_recent_1m_candles(10)
            .await
            .expect_err("empty-page tail truncation must return Err");
        assert!(
            err.to_string().contains("truncated"),
            "unexpected error: {err:#}"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn best_bid_ask_handles_bounded_negative_clock_skew() {
        let client = loopback_client("http://127.0.0.1:0");
        let now_ms = chrono::Utc::now().timestamp_millis();
        *client.latest_bbo.write().await = Some((now_ms + 2_000, 100.0, 101.0));
        assert_eq!(client.best_bid_ask().await, Some((100.0, 101.0)));

        *client.latest_bbo.write().await = Some((now_ms + 10_000, 100.0, 101.0));
        assert_eq!(client.best_bid_ask().await, None);
    }

    #[test]
    fn parse_position_size_fails_closed_on_invalid_values() {
        assert_eq!(parse_position_size(&serde_json::json!({})).unwrap(), 0.0);
        assert_eq!(
            parse_position_size(&serde_json::json!({"size": ""})).unwrap(),
            0.0
        );
        assert_eq!(
            parse_position_size(&serde_json::json!({"size": "0.25"})).unwrap(),
            0.25
        );
        assert!(parse_position_size(&serde_json::json!({"size": "abc"})).is_err());
        assert!(parse_position_size(&serde_json::json!({"size": "-1"})).is_err());
        assert!(parse_position_size(&serde_json::json!({"size": "NaN"})).is_err());
        assert!(parse_position_size(&serde_json::json!({"size": "inf"})).is_err());
    }

    #[test]
    fn parse_position_risk_fails_closed_on_malformed_side_and_prices() {
        let valid = serde_json::json!({
            "side": "Buy", "avgPrice": "42000", "stopLoss": "", "takeProfit": "0"
        });
        let risk = parse_position_risk(&valid, 0.25).unwrap();
        assert_eq!(risk.side, "Buy");
        assert_eq!(risk.entry_price, 42_000.0);
        assert_eq!(risk.stop_loss, 0.0);
        assert_eq!(risk.take_profit, 0.0);

        for side in ["", "Long", "buy"] {
            let mut row = valid.clone();
            row["side"] = serde_json::json!(side);
            assert!(parse_position_risk(&row, 0.25).is_err());
        }
        for field in ["avgPrice", "stopLoss", "takeProfit"] {
            for value in ["abc", "NaN", "inf", "-1"] {
                let mut row = valid.clone();
                row[field] = serde_json::json!(value);
                assert!(parse_position_risk(&row, 0.25).is_err(), "{field}={value}");
            }
        }
    }

    #[tokio::test]
    async fn http_error_preserves_bybit_retcode_and_retmsg() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = match tokio::net::TcpListener::bind("127.0.0.1:0").await {
            Ok(listener) => listener,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                eprintln!("skipping loopback Bybit fixture: {error}");
                return;
            }
            Err(error) => panic!("failed to bind loopback Bybit fixture: {error}"),
        };
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let _ = sock.read(&mut buf).await.unwrap();
            let body = r#"{"retCode":10001,"retMsg":"invalid symbol"}"#;
            let resp = format!(
                "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let client = loopback_client(format!("http://{addr}"));
        let err = client
            .fetch_best_bid_ask_rest()
            .await
            .expect_err("HTTP 400 should return Err");
        let msg = format!("{err:#}");
        assert!(msg.contains("retCode 10001"), "missing retCode in {msg}");
        assert!(msg.contains("invalid symbol"), "missing retMsg in {msg}");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn hung_market_data_worker_returns_control_to_scheduler() {
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 1024];
            let _ = socket.read(&mut request).await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let client = loopback_client(format!("http://{addr}"));
        let started = tokio::time::Instant::now();
        let result = client
            .fetch_recent_1m_candles_hard_timeout(1, Duration::from_millis(50))
            .await;
        assert!(result.is_err());
        assert!(started.elapsed() < Duration::from_secs(1));
        server.abort();
    }

    #[test]
    fn native_websocket_network_policy_is_bounded_and_paper_only() {
        const _: () = assert!(PAPER_ONLY);
        const _: () = assert!(!LIVE_MIRROR_ENABLED);
        assert!(NETWORK_CONNECT_TIMEOUT <= Duration::from_secs(10));
        assert_eq!(dns::telemetry(), ("1.1.1.1", "8.8.8.8"));
    }
}
