//! The native Bybit BTCUSDT perpetual market-data provider.
//!
//! This is the only desktop market source used by the trading application.
//! REST is limited to recovery/backfill; live klines, BBO, funding, and trade
//! events come from the persisted Bybit WebSocket path.

use anyhow::{Result, bail, ensure};
use async_trait::async_trait;
use std::path::PathBuf;
use std::sync::Mutex;
use tr_core::{AssetClass, Bar, Timeframe};

use crate::bybit::{BYBIT_SYMBOL, BybitClient, BybitWsEvent, PRODUCTION_STRATEGY_TIMEFRAME};
use crate::{
    BarCache, LiveFeed, MarketData, NewsItem, OptionChain, OrderBook, Quote, SearchHit,
    YieldCurves, clip,
};

pub const DEFAULT_BTC_WATCHLIST: [&str; 1] = [BYBIT_SYMBOL];

fn project_runtime_dir() -> PathBuf {
    crate::runtime_dir()
}

fn is_bybit_btc_symbol(symbol: &str) -> bool {
    let compact: String = symbol
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_uppercase();
    matches!(
        compact.as_str(),
        "BTCUSDT" | "BTCUSDTUSD" | "BTCUSDTCURNCY" | "BTCUSD"
    )
}

/// BTC paper data has one production timeframe. Enforce it at the provider
/// boundary as well as in the UI: callers such as chart paging and restored
/// preferences must not reintroduce any non-production interval.
fn btc_timeframe(_requested: Timeframe) -> Timeframe {
    PRODUCTION_STRATEGY_TIMEFRAME
}

pub struct Markets {
    bybit: BybitClient,
    name: String,
    cache_path: PathBuf,
    cache: Mutex<Option<BarCache>>,
}

impl Markets {
    pub fn new() -> Result<Self> {
        let dir = project_runtime_dir();
        std::fs::create_dir_all(&dir)?;
        let cache_path = dir.join("bars.sqlite3");
        let cache = BarCache::open(&cache_path).ok();
        Ok(Self {
            bybit: BybitClient::new(),
            name: "Bybit BTCUSDT Perpetual (paper-only)".to_string(),
            cache_path,
            cache: Mutex::new(cache),
        })
    }

    fn cache_store(&self, bars: &[Bar]) {
        if bars.is_empty() {
            return;
        }
        if let Ok(mut guard) = self.cache.lock()
            && let Some(cache) = guard.as_mut()
        {
            // Use the BTC-specific writer so every ingestion path applies the
            // rolling retention window and rejects future/non-minute rows.
            let _ = cache.store_bybit_btc_5m(bars);
        }
    }

    fn completed_5m(bars: &[Bar], now: i64) -> Result<Vec<Bar>> {
        let cutoff = now.div_euclid(300) * 300;
        let mut out: Vec<Bar> = bars.iter().copied().filter(|bar| bar.ts < cutoff).collect();
        out.sort_by_key(|bar| bar.ts);
        out.dedup_by_key(|bar| bar.ts);
        ensure!(!out.is_empty(), "Bybit returned no completed 5m candles");
        for pair in out.windows(2) {
            ensure!(
                pair[1].ts - pair[0].ts == 300,
                "Bybit 5m candle gap: {} to {}",
                pair[0].ts,
                pair[1].ts
            );
        }
        let latest = out.last().expect("checked non-empty").ts;
        ensure!(
            cutoff - latest <= 600,
            "Bybit 5m candles are stale by {} seconds",
            cutoff - latest
        );
        Ok(out)
    }

    fn production_candles(bars: &[Bar], now: i64) -> Result<Vec<Bar>> {
        let completed = Self::completed_5m(bars, now)?;
        let seconds = PRODUCTION_STRATEGY_TIMEFRAME.seconds();
        let expected = PRODUCTION_STRATEGY_TIMEFRAME.minutes() as usize / 5;
        let mut out = Vec::with_capacity(completed.len() / expected);
        let mut index = 0;
        while index < completed.len() {
            let start = PRODUCTION_STRATEGY_TIMEFRAME.bucket_start(completed[index].ts);
            let end = start + seconds;
            let mut end_index = index;
            while end_index < completed.len() && completed[end_index].ts < end {
                end_index += 1;
            }
            if end_index - index == expected
                && completed[index].ts == start
                && completed[end_index - 1].ts == end - 300
            {
                let bucket = &completed[index..end_index];
                let mut aggregate = bucket[0];
                for bar in &bucket[1..] {
                    aggregate.high = aggregate.high.max(bar.high);
                    aggregate.low = aggregate.low.min(bar.low);
                    aggregate.close = bar.close;
                    aggregate.volume += bar.volume;
                }
                aggregate.ts = start;
                out.push(aggregate);
            }
            index = end_index.max(index + 1);
        }
        ensure!(
            !out.is_empty(),
            "Bybit has no completed 35m strategy candles"
        );
        Ok(out)
    }
}

#[async_trait]
impl MarketData for Markets {
    fn name(&self) -> &str {
        &self.name
    }

    async fn history(
        &self,
        symbol: &str,
        tf: Timeframe,
        end: Option<i64>,
        limit: usize,
    ) -> Result<Vec<Bar>> {
        if !is_bybit_btc_symbol(symbol) {
            bail!("only Bybit BTCUSDT perpetual data is enabled")
        }
        let bars_1m = self.bybit.fetch_trailing_1m_candles().await?;
        self.cache_store(&bars_1m);
        let bars_1m = end.map_or(bars_1m.clone(), |end_ts| {
            bars_1m.into_iter().filter(|b| b.ts < end_ts).collect()
        });
        let tf = btc_timeframe(tf);
        let candles = if tf == PRODUCTION_STRATEGY_TIMEFRAME {
            Self::production_candles(
                &bars_1m,
                end.unwrap_or_else(|| chrono::Utc::now().timestamp()),
            )?
        } else {
            unreachable!("BTC provider timeframe must remain production timeframe")
        };
        Ok(clip(candles, None, limit))
    }

    async fn quotes(&self, symbols: &[String]) -> Result<Vec<Quote>> {
        let now = chrono::Utc::now().timestamp();
        let mut out = Vec::new();
        for symbol in symbols.iter().filter(|s| is_bybit_btc_symbol(s)) {
            let (last, prev_close) = self.bybit.fetch_24h_quote().await?;
            out.push(Quote {
                symbol: symbol.clone(),
                last,
                prev_close,
                ts: now,
                spark: vec![prev_close, last],
            });
        }
        Ok(out)
    }

    fn live(&self, symbol: &str, tf: Timeframe) -> Option<LiveFeed> {
        if !is_bybit_btc_symbol(symbol) {
            return None;
        }
        let client = self.bybit.clone();
        let cache_path = self.cache_path.clone();
        let _tf = btc_timeframe(tf);
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        tokio::spawn(async move {
            // Seed the local resampler so a higher-timeframe candle starts with
            // the complete history already available, then keep replacing the
            // forming aggregate as each Bybit 1m event arrives.
            // Do not start a live resampler with an empty seed. On a fresh
            // start that would make the 35m feed appear healthy while it
            // silently waits for a full bucket of websocket bars.
            let mut seed_backoff = std::time::Duration::from_secs(1);
            let mut m1_bars = loop {
                if tx.is_closed() {
                    return;
                }
                let seed_res = tokio::select! {
                    _ = tx.closed() => return,
                    res = client.fetch_recent_1m_candles(1_440) => res,
                };
                match seed_res {
                    Ok(bars) if !bars.is_empty() => break bars,
                    Ok(_) => tracing::warn!("Bybit live-feed seed returned no candles; retrying"),
                    Err(error) => {
                        tracing::warn!(%error, "Bybit live-feed seed unavailable; retrying")
                    }
                }
                tokio::select! {
                    _ = tx.closed() => return,
                    _ = tokio::time::sleep(seed_backoff) => {}
                }
                seed_backoff = (seed_backoff * 2).min(std::time::Duration::from_secs(30));
            };
            let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(128);
            let reader = client.clone();
            let reader_task = tokio::spawn(async move {
                if let Err(error) = reader
                    .run_public_websocket_persisted(cache_path, event_tx)
                    .await
                {
                    tracing::warn!(%error, "Bybit persisted live feed stopped");
                }
            });
            let mut last_completed_ts = None;
            loop {
                let event = tokio::select! {
                    _ = tx.closed() => break,
                    maybe_event = event_rx.recv() => match maybe_event {
                        Some(event) => event,
                        None => break,
                    },
                };
                if let BybitWsEvent::Kline { bar, confirm } = event {
                    match m1_bars.binary_search_by_key(&bar.ts, |b| b.ts) {
                        Ok(index) => m1_bars[index] = bar,
                        Err(index) => m1_bars.insert(index, bar),
                    }
                    if m1_bars.len() > 1_440 {
                        let drop_count = m1_bars.len() - 1_440;
                        m1_bars.drain(..drop_count);
                    }
                    let now = chrono::Utc::now().timestamp();
                    let completed = match Self::production_candles(&m1_bars, now) {
                        Ok(bars) => Some(bars),
                        Err(error) => {
                            tracing::warn!(%error, "Bybit live-feed 1m bars unusable; re-seeding");
                            let reseed = tokio::select! {
                                _ = tx.closed() => break,
                                res = client.fetch_recent_1m_candles(1_440) => res,
                            };
                            match reseed {
                                Ok(fresh) if !fresh.is_empty() => {
                                    m1_bars = fresh;
                                    Self::production_candles(
                                        &m1_bars,
                                        chrono::Utc::now().timestamp(),
                                    )
                                    .ok()
                                }
                                Ok(_) => {
                                    tracing::warn!("Bybit live-feed re-seed returned no candles");
                                    None
                                }
                                Err(reseed_err) => {
                                    tracing::warn!(error = %reseed_err, "Bybit live-feed re-seed failed");
                                    None
                                }
                            }
                        }
                    };
                    if let Some(aggregate) = completed.and_then(|bars| bars.into_iter().next_back())
                        && (confirm
                            || bar.ts >= aggregate.ts + PRODUCTION_STRATEGY_TIMEFRAME.seconds())
                        && last_completed_ts != Some(aggregate.ts)
                    {
                        last_completed_ts = Some(aggregate.ts);
                        if tx.send(aggregate).await.is_err() {
                            break;
                        }
                    }
                }
            }
            reader_task.abort();
        });
        Some(rx)
    }

    async fn search(&self, query: &str) -> Result<Vec<SearchHit>> {
        let q = query.trim().to_ascii_uppercase();
        if q.is_empty() || !BYBIT_SYMBOL.contains(&q) && !"BITCOIN".contains(&q) {
            return Ok(Vec::new());
        }
        Ok(vec![SearchHit {
            key: BYBIT_SYMBOL.to_string(),
            name: "BTCUSDT Bybit linear perpetual".to_string(),
            class: AssetClass::Crypto,
            exchange: Some("Bybit".to_string()),
        }])
    }

    async fn news(&self, symbol: Option<&str>) -> Result<Vec<NewsItem>> {
        if symbol.is_some_and(|s| !is_bybit_btc_symbol(s)) {
            bail!("only BTCUSDT news is enabled")
        }
        Ok(Vec::new())
    }

    async fn options(&self, symbol: &str, _expiration: Option<i64>) -> Result<OptionChain> {
        bail!("options are not supported for BTCUSDT perpetuals: {symbol}")
    }

    async fn order_book(&self, symbol: &str, depth: usize) -> Result<OrderBook> {
        if !is_bybit_btc_symbol(symbol) {
            bail!("only Bybit BTCUSDT perpetual data is enabled")
        }
        let (bid, ask) = self
            .bybit
            .best_bid_ask()
            .await
            .ok_or_else(|| anyhow::anyhow!("waiting for Bybit BTCUSDT BBO"))?;
        Ok(OrderBook {
            symbol: BYBIT_SYMBOL.to_string(),
            bids: vec![(bid, 0.0)].into_iter().take(depth.max(1)).collect(),
            asks: vec![(ask, 0.0)].into_iter().take(depth.max(1)).collect(),
            source: "Bybit BTCUSDT BBO".to_string(),
            simulated: false,
        })
    }

    async fn yield_curves(&self) -> Result<YieldCurves> {
        bail!("yield curves are not supported by the BTCUSDT-only runtime")
    }
}

#[cfg(test)]
mod tests {
    use super::{Markets, btc_timeframe, project_runtime_dir};
    use crate::MarketData;
    use tr_core::Timeframe;

    #[test]
    fn btc_provider_rejects_legacy_timeframe_requests_by_normalizing_them() {
        for requested in [Timeframe::M5, Timeframe::M4, Timeframe::M7, Timeframe::M35] {
            assert_eq!(btc_timeframe(requested), Timeframe::M35);
        }
    }

    #[test]
    fn native_provider_identifies_bybit_only_runtime() {
        let provider = Markets::new().unwrap();
        assert_eq!(provider.name(), "Bybit BTCUSDT Perpetual (paper-only)");
        assert_eq!(super::BYBIT_SYMBOL, "BTCUSDT");
    }
    use tr_core::Bar;

    #[test]
    fn production_candles_exclude_forming_bucket() {
        let bars: Vec<_> = (0..70)
            .map(|i| Bar::new(35 * 60 + i * 300, 10.0, 11.0, 9.0, 10.5, 1.0))
            .collect();
        let candles = Markets::production_candles(&bars, 35 * 60 + 70 * 300 + 1).unwrap();
        assert_eq!(candles.len(), 10);
        assert_eq!(candles[0].ts, 35 * 60);
        assert_eq!(candles[1].ts, 14 * 300);
    }

    #[test]
    fn production_candles_with_historical_end_does_not_fail_as_stale() {
        let end = 35 * 60 + 70 * 300;
        let bars: Vec<_> = (0..70)
            .map(|i| Bar::new(35 * 60 + i * 300, 10.0, 11.0, 9.0, 10.5, 1.0))
            .collect();
        // Passing a current wall-clock `now` > 180s after `end` fails as stale,
        // whereas passing `end` (as Markets::history now does) succeeds.
        assert!(Markets::production_candles(&bars, end + 600).is_err());
        let candles = Markets::production_candles(&bars, end).unwrap();
        assert_eq!(candles.len(), 10);
    }

    #[test]
    fn production_candles_reject_gaps() {
        let mut bars: Vec<_> = (0..35)
            .map(|i| Bar::new(i * 300, 10.0, 11.0, 9.0, 10.5, 1.0))
            .collect();
        bars.remove(17);
        let error = Markets::production_candles(&bars, 35 * 300 + 1).unwrap_err();
        assert!(error.to_string().contains("gap"));
    }

    #[test]
    fn runtime_is_portable_and_absolute() {
        let path = project_runtime_dir();
        assert!(path.is_absolute());
        assert!(
            path.to_string_lossy().contains("Bybit BTC Strategy Lab") || path.ends_with(".runtime")
        );
    }
}
