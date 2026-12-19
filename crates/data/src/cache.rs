//! SQLite cache of bars so the terminal can paint instantly from disk on cold start
//! and refresh from the network afterwards.

use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{Connection, params};
use tr_core::{Bar, Timeframe};

pub struct BarCache {
    conn: Connection,
}

/// A persisted Bybit linear-perpetual funding settlement.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct FundingEvent {
    pub ts: i64,
    pub rate: f64,
}

/// The only market-data cache accepted by the Bybit BTC bot: real BTCUSDT linear 5m source
/// bars and derived 35m strategy bars. The database is authoritative; callers should not
/// make a strategy decision until this succeeds.
#[cfg(not(target_arch = "wasm32"))]
impl BarCache {
    fn validate_btc_bar(tf: Timeframe, bar: &Bar) -> Result<()> {
        if !matches!(tf, Timeframe::M5 | Timeframe::M35) {
            anyhow::bail!("BTCUSDT cache only accepts canonical 5m source or 35m strategy bars");
        }
        if bar.ts <= 0 || bar.ts % tf.seconds() != 0 {
            anyhow::bail!("invalid BTCUSDT {tf} bar alignment at {}", bar.ts);
        }
        if !bar.open.is_finite()
            || !bar.high.is_finite()
            || !bar.low.is_finite()
            || !bar.close.is_finite()
            || !bar.volume.is_finite()
            || bar.open <= 0.0
            || bar.high <= 0.0
            || bar.low <= 0.0
            || bar.close <= 0.0
            || bar.volume < 0.0
            || bar.high < bar.open
            || bar.high < bar.close
            || bar.high < bar.low
            || bar.low > bar.open
            || bar.low > bar.close
        {
            anyhow::bail!("invalid BTCUSDT OHLCV data at {}", bar.ts);
        }
        Ok(())
    }

    pub fn purge_legacy_btc_1m_rows(&mut self) -> Result<usize> {
        let tx = self.conn.transaction()?;
        let removed = tx.execute(
            "DELETE FROM bars WHERE symbol = 'BTCUSDT' AND tf = '1m'",
            [],
        )?;
        tx.commit()?;
        Ok(removed)
    }

    pub fn store_bybit_btc_5m(&mut self, bars: &[Bar]) -> Result<()> {
        let now = chrono::Utc::now().timestamp();
        let cutoff =
            now - crate::TESTING_WINDOW_SECONDS - crate::WARMUP_ONE_MINUTE_BARS as i64 * 300;
        let valid: Vec<Bar> = bars
            .iter()
            .copied()
            .filter(|b| b.ts >= cutoff && b.ts + 300 <= now && b.ts % 300 == 0)
            .collect();
        if valid.len() != bars.len() {
            tracing::warn!(
                received = bars.len(),
                accepted = valid.len(),
                "discarded Bybit 5m bars outside the five-day BTCUSDT testing window plus warmup"
            );
        }
        // Insert and prune in one transaction so a failed refresh cannot leave
        // an unbounded old tail or a partially updated research snapshot.
        for bar in &valid {
            Self::validate_btc_bar(Timeframe::M5, bar)?;
        }
        let tx = self.conn.transaction()?;
        {
            let mut statement = tx.prepare_cached(
                "INSERT INTO bars (symbol, tf, ts, o, h, l, c, v)
                 VALUES ('BTCUSDT', '5m', ?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT (symbol, tf, ts) DO UPDATE SET
                   o = excluded.o, h = excluded.h, l = excluded.l,
                   c = excluded.c, v = excluded.v",
            )?;
            for bar in &valid {
                statement.execute(params![
                    bar.ts, bar.open, bar.high, bar.low, bar.close, bar.volume
                ])?;
            }
        }
        tx.execute(
            "DELETE FROM bars WHERE symbol = 'BTCUSDT' AND tf = '5m' AND ts < ?1",
            params![cutoff],
        )?;
        tx.execute(
            "DELETE FROM bars WHERE symbol = 'BTCUSDT' AND tf = '1m'",
            [],
        )?;
        tx.commit()?;
        Ok(())
    }
}

impl BarCache {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        match Self::open_once(path) {
            Ok(cache) => Ok(cache),
            Err(error) => {
                // A corrupt SQLite cache is disposable market data. Quarantine
                // it before rebuilding so the next REST/WebSocket backfill can
                // repair the data without destroying the diagnostic artifact.
                let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ");
                let quarantine = path.with_file_name(format!(
                    "{}.quarantine-{}",
                    path.file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("bars.sqlite3"),
                    stamp
                ));
                let _ = std::fs::rename(path, &quarantine);
                for suffix in ["-wal", "-shm"] {
                    let sidecar = path.with_file_name(format!(
                        "{}{}",
                        path.file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("bars.sqlite3"),
                        suffix
                    ));
                    let _ = std::fs::rename(
                        sidecar,
                        quarantine.with_extension(format!("{}{}", stamp, suffix)),
                    );
                }
                tracing::error!(%error, quarantined = %quarantine.display(), "market cache was corrupt; rebuilding empty cache");
                Self::open_once(path).with_context(|| {
                    format!("rebuilding quarantined market cache {}", path.display())
                })
            }
        }
    }

    fn open_once(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_secs(15))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS bars (
                symbol TEXT NOT NULL, tf TEXT NOT NULL, ts INTEGER NOT NULL,
                o REAL NOT NULL, h REAL NOT NULL, l REAL NOT NULL, c REAL NOT NULL, v REAL NOT NULL,
                PRIMARY KEY (symbol, tf, ts)
            ) WITHOUT ROWID;
            CREATE TABLE IF NOT EXISTS active_universe (
                symbol TEXT PRIMARY KEY,
                updated_ts INTEGER NOT NULL
            ) WITHOUT ROWID;
            CREATE TABLE IF NOT EXISTS market_events (
                symbol TEXT NOT NULL, kind TEXT NOT NULL, ts INTEGER NOT NULL,
                payload TEXT NOT NULL, PRIMARY KEY (symbol, kind, ts)
            ) WITHOUT ROWID;",
        )?;
        // BTCUSDT production has one source interval (5m) and one derived
        // strategy interval (35m). Older builds persisted exploratory 1m/4m/7m
        // rows into this shared cache; leaving them around allows a stale
        // generic cache read to resurrect a non-production series.
        conn.execute(
            "DELETE FROM bars WHERE symbol = 'BTCUSDT' AND tf NOT IN ('5m', '35m')",
            [],
        )?;
        // Transactionally purge the old canonical source on every open. This
        // covers both research bars.sqlite3 and paper_bars.sqlite3 at startup.
        let tx = conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM bars WHERE symbol = 'BTCUSDT' AND tf = '1m'",
            [],
        )?;
        tx.commit()?;
        Ok(Self { conn })
    }

    pub fn store_market_event(&mut self, kind: &str, ts: i64, payload: &str) -> Result<()> {
        self.conn.execute("INSERT INTO market_events(symbol,kind,ts,payload) VALUES ('BTCUSDT',?1,?2,?3) ON CONFLICT(symbol,kind,ts) DO UPDATE SET payload=excluded.payload", params![kind, ts, payload])?;
        Ok(())
    }

    /// Loads persisted Bybit market events in chronological order for causal
    /// execution replay. BBO and funding events are retained separately from
    /// candle data so a backtest can use the same observable data as paper.
    pub fn load_market_events(
        &self,
        kind: &str,
        start_ts: i64,
        end_ts: i64,
    ) -> Result<Vec<(i64, String)>> {
        if kind == "bbo" && start_ts < 100_000_000_000 && end_ts < 100_000_000_000 {
            let start_ms = start_ts.saturating_mul(1_000);
            let end_ms = end_ts.saturating_mul(1_000).saturating_add(999);
            let mut stmt = self.conn.prepare(
                "SELECT ts,payload FROM market_events
                 WHERE symbol='BTCUSDT' AND kind=?1
                   AND ((ts>=?2 AND ts<=?3) OR (ts>=?4 AND ts<=?5))
                 ORDER BY ts ASC",
            )?;
            let rows = stmt
                .query_map(params![kind, start_ts, end_ts, start_ms, end_ms], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?;
            return Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?);
        }
        let mut stmt = self.conn.prepare(
            "SELECT ts,payload FROM market_events
             WHERE symbol='BTCUSDT' AND kind=?1 AND ts>=?2 AND ts<=?3
             ORDER BY ts ASC",
        )?;
        let rows = stmt.query_map(params![kind, start_ts, end_ts], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Loads valid funding settlements in time order. The market_events primary
    /// key makes ingestion idempotent; this method also de-duplicates malformed
    /// duplicate payloads defensively for restart-safe accounting.
    pub fn load_funding_events(&self, start_ts: i64, end_ts: i64) -> Result<Vec<FundingEvent>> {
        let mut out = Vec::new();
        for (ts, payload) in self.load_market_events("funding", start_ts, end_ts)? {
            let rate = serde_json::from_str::<serde_json::Value>(&payload)
                .ok()
                .and_then(|v| v.get("rate").and_then(|r| r.as_f64()))
                .filter(|r| r.is_finite() && r.abs() < 0.1);
            if let Some(rate) = rate
                && !out.iter().any(|event: &FundingEvent| event.ts == ts)
            {
                out.push(FundingEvent { ts, rate });
            }
        }
        Ok(out)
    }

    pub fn store(&mut self, symbol: &str, tf: Timeframe, bars: &[Bar]) -> Result<()> {
        if !symbol.eq_ignore_ascii_case(crate::bybit::BYBIT_SYMBOL) {
            anyhow::bail!("only BTCUSDT market data may be persisted");
        }
        if !matches!(tf, Timeframe::M5 | Timeframe::M35) {
            anyhow::bail!("BTCUSDT cache only accepts canonical 5m source or 35m strategy bars");
        }
        if tf == Timeframe::M5 && bars.iter().any(|bar| bar.ts % Timeframe::M5.seconds() != 0) {
            anyhow::bail!("rejecting unaligned BTCUSDT 5m bar");
        }
        if tf == Timeframe::M35
            && bars
                .iter()
                .any(|bar| bar.ts % Timeframe::M35.seconds() != 0)
        {
            anyhow::bail!("rejecting unaligned BTCUSDT 35m bar");
        }
        let now = chrono::Utc::now().timestamp();
        if bars
            .iter()
            .any(|bar| bar.ts > now || bar.ts + tf.seconds() > now)
        {
            anyhow::bail!("rejecting future or incomplete BTCUSDT bar");
        }
        for bar in bars {
            Self::validate_btc_bar(tf, bar)?;
        }
        let tx = self.conn.transaction()?;
        {
            let mut st = tx.prepare_cached(
                "INSERT INTO bars (symbol, tf, ts, o, h, l, c, v) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT (symbol, tf, ts) DO UPDATE SET o = excluded.o, h = excluded.h, l = excluded.l,
                   c = excluded.c, v = excluded.v
                 WHERE bars.ts >= (strftime('%s', 'now') - 600) OR excluded.tf != '5m'",
            )?;
            for b in bars {
                st.execute(params![
                    symbol,
                    tf.label(),
                    b.ts,
                    b.open,
                    b.high,
                    b.low,
                    b.close,
                    b.volume
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Returns the newest bar timestamp stored for `(symbol, tf)`, if any.
    pub fn latest_bar_ts(&self, symbol: &str, tf: Timeframe) -> Option<i64> {
        self.conn
            .query_row(
                "SELECT MAX(ts) FROM bars WHERE symbol = ?1 AND tf = ?2",
                params![symbol, tf.label()],
                |r| r.get::<_, Option<i64>>(0),
            )
            .ok()
            .flatten()
    }

    /// Returns the earliest stored Unix timestamp (`MIN(ts)`) for `symbol` and `tf`, used for historical backfill.
    pub fn earliest_bar_ts(&self, symbol: &str, tf: Timeframe) -> Option<i64> {
        self.conn
            .query_row(
                "SELECT MIN(ts) FROM bars WHERE symbol = ?1 AND tf = ?2",
                params![symbol, tf.label()],
                |r| r.get::<_, Option<i64>>(0),
            )
            .ok()
            .flatten()
    }

    /// Returns the total number of stored bars for `symbol` and `tf`, used to check the five-day-plus-warmup backfill threshold.
    pub fn bar_count(&self, symbol: &str, tf: Timeframe) -> usize {
        self.conn
            .query_row(
                "SELECT COUNT(*) FROM bars WHERE symbol = ?1 AND tf = ?2",
                params![symbol, tf.label()],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0)
            .max(0) as usize
    }

    /// The most recent `limit` cached bars, ascending.
    pub fn load(&self, symbol: &str, tf: Timeframe, limit: usize) -> Result<Vec<Bar>> {
        if symbol.eq_ignore_ascii_case(crate::bybit::BYBIT_SYMBOL)
            && !matches!(tf, Timeframe::M5 | Timeframe::M35)
        {
            anyhow::bail!("BTCUSDT cache only accepts canonical 5m source or 35m strategy bars");
        }
        let mut st = self.conn.prepare_cached(
            "SELECT ts, o, h, l, c, v FROM bars WHERE symbol = ?1 AND tf = ?2 ORDER BY ts DESC LIMIT ?3",
        )?;
        let mut bars: Vec<Bar> = st
            .query_map(
                params![symbol, tf.label(), i64::try_from(limit).unwrap_or(i64::MAX)],
                |r| {
                    Ok(Bar::new(
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )?
            .collect::<rusqlite::Result<_>>()?;
        bars.reverse();
        if symbol.eq_ignore_ascii_case(crate::bybit::BYBIT_SYMBOL) {
            for bar in &bars {
                Self::validate_btc_bar(tf, bar)?;
            }
        }
        Ok(bars)
    }

    /// Persists the fixed Bybit BTCUSDT universe in SQLite.
    pub fn save_active_universe(&mut self, symbols: &[String]) -> Result<()> {
        let now = chrono::Utc::now().timestamp();
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM active_universe", [])?;
        {
            let mut st = tx.prepare_cached(
                "INSERT INTO active_universe (symbol, updated_ts) VALUES (?1, ?2)
                 ON CONFLICT (symbol) DO UPDATE SET updated_ts = excluded.updated_ts",
            )?;
            for sym in symbols {
                if !sym.eq_ignore_ascii_case(crate::bybit::BYBIT_SYMBOL) {
                    continue;
                }
                st.execute(params![crate::bybit::BYBIT_SYMBOL, now])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Loads the persisted active Bybit universe; it can only contain BTCUSDT.
    pub fn load_active_universe(&self) -> Result<Vec<String>> {
        let mut st = self
            .conn
            .prepare_cached("SELECT symbol FROM active_universe WHERE symbol = 'BTCUSDT'")?;
        let rows = st.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows.flatten() {
            if r.eq_ignore_ascii_case(crate::bybit::BYBIT_SYMBOL)
                && !out.contains(&crate::bybit::BYBIT_SYMBOL.to_string())
            {
                out.push(crate::bybit::BYBIT_SYMBOL.to_string());
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod universe_tests {
    use super::*;

    #[test]
    fn active_universe_is_btc_only() {
        let mut cache = BarCache::open_in_memory().unwrap();
        cache
            .save_active_universe(&["BTCUSDT".into(), "ETHUSDT".into(), "MRNA-USD".into()])
            .unwrap();
        let loaded = cache.load_active_universe().unwrap();
        assert_eq!(loaded, vec!["BTCUSDT".to_string()]);
    }

    #[test]
    fn latest_bar_ts_returns_max_ts_without_duplicates() {
        let mut cache = BarCache::open_in_memory().unwrap();
        let b1 = Bar::new(1_700_000_100, 100.0, 101.0, 99.0, 100.5, 10.0);
        let b2 = Bar::new(1_700_000_400, 100.5, 102.0, 100.0, 101.5, 12.0);
        cache.store("BTCUSDT", Timeframe::M5, &[b1, b2]).unwrap();
        // Upserting the same timestamp updates in-place with zero duplicates.
        let b2_upd = Bar::new(1_700_000_400, 100.5, 102.5, 100.0, 102.0, 15.0);
        cache.store("BTCUSDT", Timeframe::M5, &[b2_upd]).unwrap();
        assert_eq!(
            cache.latest_bar_ts("BTCUSDT", Timeframe::M5),
            Some(1_700_000_400)
        );
        assert_eq!(cache.load("BTCUSDT", Timeframe::M5, 10).unwrap().len(), 2);
    }

    #[test]
    fn rejects_unaligned_five_minute_btc_bars() {
        let mut cache = BarCache::open_in_memory().unwrap();
        let bar = Bar::new(1_700_000_001, 100.0, 101.0, 99.0, 100.5, 10.0);
        let error = cache.store("BTCUSDT", Timeframe::M5, &[bar]).unwrap_err();
        assert!(error.to_string().contains("unaligned"));
    }

    #[test]
    fn funding_events_are_idempotent_and_ordered() {
        let mut cache = BarCache::open_in_memory().unwrap();
        cache
            .store_market_event("funding", 300, r#"{"rate":0.001}"#)
            .unwrap();
        cache
            .store_market_event("funding", 100, r#"{"rate":-0.0005}"#)
            .unwrap();
        cache
            .store_market_event("funding", 300, r#"{"rate":0.002}"#)
            .unwrap();
        let events = cache.load_funding_events(0, 400).unwrap();
        assert_eq!(
            events,
            vec![
                FundingEvent {
                    ts: 100,
                    rate: -0.0005
                },
                FundingEvent {
                    ts: 300,
                    rate: 0.002
                }
            ]
        );
    }

    #[test]
    fn bbo_events_preserve_millisecond_precision_and_query_by_seconds() {
        let mut cache = BarCache::open_in_memory().unwrap();
        cache
            .store_market_event("bbo", 1_700_000_000_100, r#"{"bid":100.0,"ask":101.0}"#)
            .unwrap();
        cache
            .store_market_event("bbo", 1_700_000_000_500, r#"{"bid":100.5,"ask":101.5}"#)
            .unwrap();
        let events = cache
            .load_market_events("bbo", 1_700_000_000, 1_700_000_000)
            .unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].0, 1_700_000_000_100);
        assert_eq!(events[1].0, 1_700_000_000_500);
    }

    #[test]
    fn invalid_bar_is_rejected_before_persistence() {
        let mut cache = BarCache::open_in_memory().unwrap();
        let invalid = Bar::new(1_700_000_000, 100.0, 99.0, 98.0, 100.0, 1.0);
        assert!(cache.store("BTCUSDT", Timeframe::M5, &[invalid]).is_err());
        assert_eq!(cache.bar_count("BTCUSDT", Timeframe::M1), 0);
    }

    #[test]
    fn reopening_cache_removes_legacy_btc_intervals() {
        let path = std::env::temp_dir().join(format!(
            "bybit-cache-{}-{}.sqlite3",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        {
            let mut cache = BarCache::open(&path).unwrap();
            let bar_ts = (chrono::Utc::now().timestamp() - 3_600).div_euclid(300) * 300;
            let bar = Bar::new(bar_ts, 100.0, 101.0, 99.0, 100.5, 1.0);
            cache.store("BTCUSDT", Timeframe::M5, &[bar]).unwrap();
            cache
                .conn
                .execute(
                    "INSERT INTO bars(symbol,tf,ts,o,h,l,c,v) VALUES ('BTCUSDT','4m',?1,100,101,99,100.5,1)",
                    params![bar.ts],
                )
                .unwrap();
            cache
                .conn
                .execute(
                    "INSERT INTO bars(symbol,tf,ts,o,h,l,c,v) VALUES ('BTCUSDT','7m',?1,100,101,99,100.5,1)",
                    params![bar.ts],
                )
                .unwrap();
        }
        let cache = BarCache::open(&path).unwrap();
        assert_eq!(cache.bar_count("BTCUSDT", Timeframe::M5), 1);
        assert_eq!(cache.bar_count("BTCUSDT", Timeframe::M4), 0);
        assert_eq!(cache.bar_count("BTCUSDT", Timeframe::M7), 0);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn bybit_five_minute_store_atomically_prunes_old_source_bars() {
        let mut cache = BarCache::open_in_memory().unwrap();
        let now = chrono::Utc::now().timestamp();
        let old_ts =
            (now - crate::TESTING_WINDOW_SECONDS - crate::WARMUP_ONE_MINUTE_BARS as i64 * 60 - 60)
                .div_euclid(60)
                * 60;
        cache
            .conn
            .execute(
                "INSERT INTO bars(symbol,tf,ts,o,h,l,c,v) VALUES ('BTCUSDT','1m',?1,100,101,99,100,1)",
                params![old_ts],
            )
            .unwrap();
        let current_ts = (now - 600).div_euclid(300) * 300;
        cache
            .store_bybit_btc_5m(&[Bar::new(current_ts, 100.0, 101.0, 99.0, 100.0, 1.0)])
            .unwrap();
        assert_eq!(cache.bar_count("BTCUSDT", Timeframe::M1), 0);
        assert_eq!(cache.bar_count("BTCUSDT", Timeframe::M5), 1);
        assert_eq!(
            cache.earliest_bar_ts("BTCUSDT", Timeframe::M5),
            Some(current_ts)
        );
    }

    #[test]
    fn store_rejects_legacy_btc_intervals_and_unaligned_35m() {
        let mut cache = BarCache::open_in_memory().unwrap();
        let bar = Bar::new(60, 1.0, 1.0, 1.0, 1.0, 1.0);
        assert!(cache.store("BTCUSDT", Timeframe::M4, &[bar]).is_err());
        assert!(cache.store("BTCUSDT", Timeframe::M35, &[bar]).is_err());
    }

    #[test]
    fn store_rejects_incomplete_or_future_35m_bars() {
        let mut cache = BarCache::open_in_memory().unwrap();
        let now = chrono::Utc::now().timestamp();
        let current_bucket = now - now.rem_euclid(Timeframe::M35.seconds());
        let current = Bar::new(current_bucket, 1.0, 1.0, 1.0, 1.0, 1.0);
        assert!(cache.store("BTCUSDT", Timeframe::M35, &[current]).is_err());
        let future = Bar::new(
            current_bucket + 2 * Timeframe::M35.seconds(),
            1.0,
            1.0,
            1.0,
            1.0,
            1.0,
        );
        assert!(cache.store("BTCUSDT", Timeframe::M35, &[future]).is_err());
    }

    #[test]
    fn store_rejects_incomplete_one_minute_bar() {
        let mut cache = BarCache::open_in_memory().unwrap();
        let now = chrono::Utc::now().timestamp();
        let current_minute = now - now.rem_euclid(Timeframe::M5.seconds());
        let current = Bar::new(current_minute, 1.0, 1.0, 1.0, 1.0, 1.0);
        assert!(cache.store("BTCUSDT", Timeframe::M5, &[current]).is_err());
    }

    #[test]
    fn btc_load_rejects_legacy_interval_even_if_inserted_outside_api() {
        let cache = BarCache::open_in_memory().unwrap();
        cache
            .conn
            .execute(
                "INSERT INTO bars(symbol,tf,ts,o,h,l,c,v) VALUES ('BTCUSDT','4m',60,1,1,1,1,1)",
                [],
            )
            .unwrap();
        assert!(cache.load("BTCUSDT", Timeframe::M4, 10).is_err());
    }

    #[test]
    fn btc_load_rejects_corrupt_rows_inserted_outside_api() {
        let cache = BarCache::open_in_memory().unwrap();
        let ts = (chrono::Utc::now().timestamp() - 600).div_euclid(300) * 300;
        cache
            .conn
            .execute("INSERT INTO bars(symbol,tf,ts,o,h,l,c,v) VALUES ('BTCUSDT','5m',?1,100,99,98,100,1)", params![ts])
            .unwrap();
        let error = cache.load("BTCUSDT", Timeframe::M5, 10).unwrap_err();
        assert!(error.to_string().contains("invalid BTCUSDT OHLCV"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_and_load_recent() {
        let mut c = BarCache::open_in_memory().unwrap();
        let now_minute = chrono::Utc::now().timestamp().div_euclid(300) * 300;
        let bars: Vec<Bar> = (0..50)
            .map(|i| Bar::new(now_minute - (50 - i) * 300, 1.0, 2.0, 0.5, 1.5, 10.0))
            .collect();
        c.store("BTCUSDT", Timeframe::M5, &bars).unwrap();
        c.store(
            "BTCUSDT",
            Timeframe::M5,
            &[Bar::new(now_minute - 300, 1.0, 3.0, 0.5, 2.5, 11.0)],
        )
        .unwrap();
        let got = c.load("BTCUSDT", Timeframe::M5, 10).unwrap();
        assert_eq!(got.len(), 10);
        assert_eq!(got[0].ts, now_minute - 10 * 300);
        assert_eq!(got[9].close, 2.5);
        assert!(c.load("BTCUSDT", Timeframe::M35, 10).is_ok());
    }
}
