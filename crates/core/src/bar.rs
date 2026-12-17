use chrono::{DateTime, Datelike, FixedOffset, NaiveDate, Timelike, Utc};
use serde::{Deserialize, Serialize};

use crate::Timeframe;

/// Translates any UTC timestamp to Australian Eastern Time (Sydney: AEST / AEDT),
/// accurately switching between Australian Eastern Daylight Time (AEDT: UTC+11)
/// and Australian Eastern Standard Time (AEST: UTC+10).
pub fn utc_to_sydney_time(ts: i64) -> Option<DateTime<FixedOffset>> {
    let utc_dt = DateTime::from_timestamp(ts, 0)?;
    let year = utc_dt.year();

    // April first Sunday: DST ends (AEDT UTC+11 -> AEST UTC+10) at 03:00 AEDT (16:00 UTC Saturday)
    let april_first = NaiveDate::from_ymd_opt(year, 4, 1)?.and_hms_opt(0, 0, 0)?;
    let apr_weekday = april_first.weekday().num_days_from_sunday();
    let first_sunday_apr = if apr_weekday == 0 {
        1
    } else {
        1 + (7 - apr_weekday)
    };
    let dst_end_naive = NaiveDate::from_ymd_opt(year, 4, first_sunday_apr)?.and_hms_opt(3, 0, 0)?;
    let dst_end =
        DateTime::<Utc>::from_naive_utc_and_offset(dst_end_naive, Utc).timestamp() - 11 * 3600;

    // October first Sunday: DST begins (AEST UTC+10 -> AEDT UTC+11) at 02:00 AEST (16:00 UTC Saturday)
    let oct_first = NaiveDate::from_ymd_opt(year, 10, 1)?.and_hms_opt(0, 0, 0)?;
    let oct_weekday = oct_first.weekday().num_days_from_sunday();
    let first_sunday_oct = if oct_weekday == 0 {
        1
    } else {
        1 + (7 - oct_weekday)
    };
    let dst_start_naive =
        NaiveDate::from_ymd_opt(year, 10, first_sunday_oct)?.and_hms_opt(2, 0, 0)?;
    let dst_start =
        DateTime::<Utc>::from_naive_utc_and_offset(dst_start_naive, Utc).timestamp() - 10 * 3600;

    let offset_seconds = if ts < dst_end || ts >= dst_start {
        11 * 3600 // AEDT (UTC+11)
    } else {
        10 * 3600 // AEST (UTC+10)
    };

    let offset = FixedOffset::east_opt(offset_seconds)?;
    Some(utc_dt.with_timezone(&offset))
}

/// Returns true if the date is a standard weekday trading session (Monday through Friday, excluding public holidays).
/// Weekends and public holidays are completely blank candle-wise.
pub fn is_session_trading_day(date: NaiveDate) -> bool {
    let weekday = date.weekday().num_days_from_sunday();
    if weekday == 0 || weekday == 6 {
        return false;
    }
    !is_session_holiday(date)
}

/// Returns the previous valid weekday trading day before `date`.
pub fn prev_session_trading_day(mut date: NaiveDate) -> NaiveDate {
    while let Some(prev) = date.pred_opt() {
        date = prev;
        if is_session_trading_day(date) {
            return date;
        }
    }
    date
}

/// Computes Gregorian Easter Sunday using the Meeus/Jones/Butcher algorithm.
fn easter_sunday(year: i32) -> Option<NaiveDate> {
    let a = year.rem_euclid(19);
    let b = year.div_euclid(100);
    let c = year.rem_euclid(100);
    let d = b.div_euclid(4);
    let e = b.rem_euclid(4);
    let f = (b + 8).div_euclid(25);
    let g = (b - f + 1).div_euclid(3);
    let h = (19 * a + b - d - g + 15).rem_euclid(30);
    let i = c.div_euclid(4);
    let k = c.rem_euclid(4);
    let l = (32 + 2 * e + 2 * i - h - k).rem_euclid(7);
    let m = (a + 11 * h + 22 * l).div_euclid(451);
    let month = (h + l - 7 * m + 114).div_euclid(31) as u32;
    let day = ((h + l - 7 * m + 114).rem_euclid(31) + 1) as u32;
    NaiveDate::from_ymd_opt(year, month, day)
}

/// Official session public holidays.
pub fn is_session_holiday(date: NaiveDate) -> bool {
    session_holiday_name(date).is_some()
}

/// Official name of a public holiday or trading shutdown, if any.
pub fn session_holiday_name(date: NaiveDate) -> Option<&'static str> {
    let (year, month, day) = (date.year(), date.month(), date.day());
    if month == 1 && (day == 1 || (day == 2 && date.weekday() == chrono::Weekday::Mon)) {
        return Some("New Year's Day");
    }
    if month == 1
        && (day == 26 || ((day == 27 || day == 28) && date.weekday() == chrono::Weekday::Mon))
    {
        return Some("Australia Day");
    }
    if month == 4 && (day == 25 || (day == 27 && date.weekday() == chrono::Weekday::Mon)) {
        return Some("ANZAC Day");
    }
    if month == 6 && date.weekday() == chrono::Weekday::Mon && (8..=14).contains(&day) {
        return Some("King's Birthday");
    }
    if let Some(easter) = easter_sunday(year) {
        if easter.pred_opt().and_then(|d| d.pred_opt()) == Some(date) {
            return Some("Good Friday");
        }
        if easter.succ_opt() == Some(date) {
            return Some("Easter Monday");
        }
    }
    if month == 12 && day == 25 {
        return Some("Christmas Day");
    }
    if month == 12
        && (day == 26
            || ((day == 27 || day == 28)
                && (date.weekday() == chrono::Weekday::Mon
                    || date.weekday() == chrono::Weekday::Tue)))
    {
        return Some("Boxing Day");
    }
    None
}

/// Returns true if date is an early close day.
pub fn is_session_early_close(date: NaiveDate) -> bool {
    let (month, day) = (date.month(), date.day());
    // Christmas Eve and New Year's Eve early close
    (month == 12 && day == 24) || (month == 12 && day == 31)
}

/// Represents a weekly trading session block containing its constituent daily session candles.
///
/// Accounts for public holidays and trading shutdowns:
/// - Standard full trading week: 5 sessions (Monday to Friday)
/// - Holiday shortened week: 4 sessions or 3 sessions
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WeeklySessionBlock {
    pub iso_year: i32,
    pub iso_week: u32,
    /// Monday date of the calendar week
    pub week_start_date: NaiveDate,
    /// Friday date of the calendar week
    pub week_end_date: NaiveDate,
    /// Total trading sessions actually conducted in this week (accounting for holidays/shutdowns)
    pub session_count: usize,
    /// Names of public holidays / shutdown days observed during this week
    pub holidays_observed: Vec<String>,
    /// Constituent Custom Daily candlestick bars for this week's active sessions
    pub daily_bars: Vec<Bar>,
}

/// Groups Custom Daily or hourly bars strictly into weekly trading session blocks.
/// Each block reflects the actual trading sessions conducted each week (5 for standard weeks,
/// 4 or 3 for holiday-shortened weeks), respecting public holidays and shutdowns.
pub fn group_sessions_by_week(bars: &[Bar]) -> Vec<WeeklySessionBlock> {
    if bars.is_empty() {
        return Vec::new();
    }
    let mut sorted_ts: Vec<i64> = bars.iter().map(|b| b.ts).collect();
    sorted_ts.sort_unstable();
    sorted_ts.dedup();
    let is_intraday = sorted_ts.windows(2).any(|w| w[1] - w[0] < 3600 * 20);
    let daily_bars = if is_intraday {
        aggregate_custom_daily(bars)
    } else {
        bars.to_vec()
    };

    let mut by_week: std::collections::BTreeMap<(i32, u32), Vec<Bar>> =
        std::collections::BTreeMap::new();
    for b in daily_bars {
        if let Some(syd) = utc_to_sydney_time(b.ts) {
            let iso_week = syd.iso_week();
            by_week
                .entry((iso_week.year(), iso_week.week()))
                .or_default()
                .push(b);
        }
    }

    let mut blocks = Vec::with_capacity(by_week.len());
    for ((iso_year, iso_week), mut week_bars) in by_week {
        week_bars.sort_by_key(|b| b.ts);
        let mon = NaiveDate::from_isoywd_opt(iso_year, iso_week, chrono::Weekday::Mon)
            .unwrap_or_default();
        let fri = NaiveDate::from_isoywd_opt(iso_year, iso_week, chrono::Weekday::Fri)
            .unwrap_or_default();

        let mut holidays = Vec::new();
        let mut cur = mon;
        while cur <= fri {
            if let Some(hname) = session_holiday_name(cur) {
                holidays.push(format!("{}: {}", cur.format("%b %d"), hname));
            }
            cur += chrono::Duration::days(1);
        }

        blocks.push(WeeklySessionBlock {
            iso_year,
            iso_week,
            week_start_date: mon,
            week_end_date: fri,
            session_count: week_bars.len(),
            holidays_observed: holidays,
            daily_bars: week_bars,
        });
    }

    blocks
}

/// Groups candlestick bars strictly by Sydney trading date.
///
/// Rules:
/// - Weekends and official public holidays are completely blank candle-wise.
/// - Delayed ticks arriving outside regular trading session hours (overnight/pre-market < 10:00,
///   weekends, holidays, or post-session closing auction prints) are DELIBERATELY EXCLUDED:
///   Friday close candle must never absorb delayed prints (because data delays mean the candle
///   was never available for placing an order during that session), and the next day must never
///   absorb it either.
pub fn group_candles_by_date(bars: &[Bar]) -> Vec<Bar> {
    if bars.is_empty() {
        return Vec::new();
    }

    let mut sorted = bars.to_vec();
    sorted.sort_by_key(|b| b.ts);

    let mut out: Vec<Bar> = Vec::with_capacity(sorted.len());

    for b in sorted {
        let Some(syd) = utc_to_sydney_time(b.ts) else {
            out.push(b);
            continue;
        };

        let syd_date = syd.date_naive();
        // 1. Weekends and public holidays: deliberately excluded.
        // Never absorbed into Friday's close, and next day never absorbs them.
        if !is_session_trading_day(syd_date) {
            continue;
        }

        let hour = syd.hour();

        // 2. Pre-open prints before 10:00 AM: deliberately excluded.
        // Never absorbed into previous day's close, and next day never absorbs them.
        if hour < 10 {
            continue;
        }

        // 3. Post-close delayed auction prints (hour > 16, or minute > 0 after 16:00):
        // Deliberately excluded. Due to data delays, closing auction prints are never available
        // during that day's session for actually placing an order. Friday close candle must NEVER
        // absorb them, and next day must NEVER absorb them.
        if hour > 16 || (hour == 16 && syd.minute() > 0) {
            continue;
        }

        // Calculate bucket timestamp in Sydney time (10:00 .. 16:00)
        let bucket_syd = syd.date_naive().and_hms_opt(hour, 0, 0);
        let Some(bucket_dt) = bucket_syd else {
            out.push(b);
            continue;
        };

        let offset = syd.offset();
        let bucket_utc = bucket_dt.and_utc().timestamp() - offset.local_minus_utc() as i64;

        if let Some(last) = out.last_mut()
            && last.ts == bucket_utc
        {
            last.high = last.high.max(b.high);
            last.low = last.low.min(b.low);
            last.close = b.close;
            last.volume += b.volume;
            continue;
        }

        out.push(Bar {
            ts: bucket_utc,
            open: b.open,
            high: b.high,
            low: b.low,
            close: b.close,
            volume: b.volume,
        });
    }

    out
}

/// Aggregates 1-hour candlestick bars into a single Custom Daily Candle per weekday trading day.
///
/// Rules:
/// - Includes: from the first candle (10:00 AM Sydney) to the second-last candle (15:00 PM Sydney).
/// - Ignores: the last hour candle of the day (16:00 PM Sydney / closing auction).
/// - Weekends and public holidays are completely blank candle-wise.
///
/// OHLCV composition:
/// - Open: Open price of the 10:00 AM first candle.
/// - High: Maximum high across all candles from 10:00 to 15:00.
/// - Low: Minimum low across all candles from 10:00 to 15:00.
/// - Close: Close price of the 15:00 PM second-last candle.
/// - Volume: Total volume accumulated from 10:00 to 15:00.
/// - Timestamp: 10:00 AM session open timestamp for that trading day.
pub fn aggregate_custom_daily(bars: &[Bar]) -> Vec<Bar> {
    if bars.is_empty() {
        return Vec::new();
    }

    let clean_bars = group_candles_by_date(bars);

    let mut by_date: std::collections::BTreeMap<NaiveDate, Vec<Bar>> =
        std::collections::BTreeMap::new();
    for b in clean_bars {
        if let Some(syd) = utc_to_sydney_time(b.ts) {
            let date = syd.date_naive();
            if is_session_trading_day(date) {
                by_date.entry(date).or_default().push(b);
            }
        }
    }

    let mut custom_daily = Vec::with_capacity(by_date.len());

    for (_date, mut session_bars) in by_date {
        session_bars.sort_by_key(|b| b.ts);

        // Keep candles from 10:00 to 15:00 (strictly ignoring the 16:00 last candle)
        let eligible: Vec<Bar> = session_bars
            .into_iter()
            .filter(|b| {
                if let Some(syd) = utc_to_sydney_time(b.ts) {
                    let hour = syd.hour();
                    (10..=15).contains(&hour)
                } else {
                    false
                }
            })
            .collect();

        if eligible.is_empty() {
            continue;
        }

        let first = &eligible[0];
        let last = eligible.last().unwrap();

        let open = first.open;
        let close = last.close;
        let mut high = f64::NEG_INFINITY;
        let mut low = f64::INFINITY;
        let mut volume = 0.0;

        for b in &eligible {
            high = high.max(b.high);
            low = low.min(b.low);
            volume += b.volume;
        }

        // Canonical 10:00 AM Sydney session open timestamp for this trading date
        let session_open_ts = if let Some(syd_10am) = _date.and_hms_opt(10, 0, 0) {
            let offset_sec = utc_to_sydney_time(first.ts)
                .map(|s| s.offset().local_minus_utc())
                .unwrap_or(11 * 3600);
            syd_10am.and_utc().timestamp() - offset_sec as i64
        } else {
            first.ts
        };

        custom_daily.push(Bar {
            ts: session_open_ts,
            open,
            high,
            low,
            close,
            volume,
        });
    }

    custom_daily
}

/// One OHLCV bar. `ts` is the bar open time in Unix seconds (UTC).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Bar {
    pub ts: i64,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: f64,
}

impl Bar {
    pub fn new(ts: i64, open: f64, high: f64, low: f64, close: f64, volume: f64) -> Self {
        Self {
            ts,
            open,
            high,
            low,
            close,
            volume,
        }
    }

    /// Typical price (high + low + close) / 3, used by VWAP.
    pub fn hlc3(&self) -> f64 {
        (self.high + self.low + self.close) / 3.0
    }

    pub fn is_up(&self) -> bool {
        self.close >= self.open
    }

    /// Merge a live update for the same bar: keep the original open, widen the range,
    /// take the latest close and the larger volume (partial streams undercount).
    pub fn absorb(&mut self, live: &Bar) {
        debug_assert_eq!(self.ts, live.ts);
        self.high = self.high.max(live.high);
        self.low = self.low.min(live.low);
        self.close = live.close;
        self.volume = self.volume.max(live.volume);
    }
}

/// A symbol's bars at one timeframe, sorted by `ts` ascending with no duplicates.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Series {
    pub symbol: String,
    pub timeframe: Timeframe,
    pub bars: Vec<Bar>,
}

impl Series {
    pub fn new(symbol: impl Into<String>, timeframe: Timeframe, bars: Vec<Bar>) -> Self {
        let mut s = Self {
            symbol: symbol.into(),
            timeframe,
            bars,
        };
        s.normalize();
        s
    }

    /// Sort by time and drop duplicate timestamps (last write wins).
    pub fn normalize(&mut self) {
        self.bars.sort_by_key(|b| b.ts);
        let mut out: Vec<Bar> = Vec::with_capacity(self.bars.len());
        for b in self.bars.drain(..) {
            match out.last_mut() {
                Some(last) if last.ts == b.ts => *last = b,
                _ => out.push(b),
            }
        }
        self.bars = out;
    }

    pub fn len(&self) -> usize {
        self.bars.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bars.is_empty()
    }

    pub fn closes(&self) -> Vec<f64> {
        self.bars.iter().map(|b| b.close).collect()
    }

    /// Index of the first bar with `ts >= t` (may equal `len()`).
    pub fn lower_bound(&self, t: i64) -> usize {
        self.bars.partition_point(|b| b.ts < t)
    }

    /// Index of the bar containing time `t`, i.e. the last bar with `ts <= t`.
    pub fn index_at_or_before(&self, t: i64) -> Option<usize> {
        let i = self.bars.partition_point(|b| b.ts <= t);
        i.checked_sub(1)
    }

    /// Apply one live bar by its `ts`: absorb it into the bar of the same period, append it if
    /// newer, or insert it where a period is missing (a feed backfilling a gap after an outage).
    /// Bars older than the whole series are ignored; paging loads those. Returns true if the
    /// series changed.
    pub fn apply_live_for(tf: Timeframe, bars: &mut Vec<Bar>, mut live: Bar) -> bool {
        if tf == Timeframe::CustomDaily
            && live.ts > 946684800
            && let Some(syd_live) = utc_to_sydney_time(live.ts)
        {
            // 1. Deliberately exclude weekend and public holiday prints:
            // Never absorbed into Friday's close, and next day never absorbs them.
            if !is_session_trading_day(syd_live.date_naive()) {
                return false;
            }

            // 2. Deliberately exclude pre-10:00 prints and post-16:00 closing auction prints:
            // Due to data delays, the closing candle is never available during that day's session
            // for placing an order; Friday close candle must NEVER absorb delayed prints,
            // and the next day must NEVER absorb them.
            if syd_live.hour() < 10 || syd_live.hour() >= 16 {
                return false;
            }

            // Normalize live timestamp to 10:00 Sydney session open.
            live.ts = Timeframe::CustomDaily.bucket_start(live.ts);

            // 3. Intraday quote updates for the current session:
            if let Some(last) = bars.last_mut()
                && let Some(syd_last) = utc_to_sydney_time(last.ts)
                && syd_last.date_naive() == syd_live.date_naive()
            {
                let before = *last;
                last.high = last.high.max(live.high);
                last.low = last.low.min(live.low);
                last.close = live.close;
                last.volume = last.volume.max(live.volume);
                return *last != before;
            }
        }

        Self::apply_live(bars, live)
    }

    /// Apply a live bar without timeframe-specific session filtering.
    pub fn apply_live(bars: &mut Vec<Bar>, live: Bar) -> bool {
        if bars.last().is_none_or(|last| last.ts < live.ts) {
            bars.push(live);
            return true;
        }
        match bars.binary_search_by_key(&live.ts, |b| b.ts) {
            Ok(i) => {
                let before = bars[i];
                bars[i].absorb(&live);
                bars[i] != before
            }
            Err(0) => false,
            Err(i) => {
                bars.insert(i, live);
                true
            }
        }
    }

    /// Merge newer bars (e.g. a streaming update) into the series.
    pub fn merge(&mut self, bars: impl IntoIterator<Item = Bar>) {
        let mut tail_only = true;
        for b in bars {
            match self.bars.last_mut() {
                Some(last) if last.ts == b.ts => *last = b,
                Some(last) if last.ts > b.ts => {
                    tail_only = false;
                    self.bars.push(b);
                }
                _ => self.bars.push(b),
            }
        }
        if !tail_only {
            self.normalize();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b(ts: i64, c: f64) -> Bar {
        Bar::new(ts, c, c, c, c, 1.0)
    }

    #[test]
    fn normalize_sorts_and_dedups() {
        let s = Series::new(
            "X",
            Timeframe::M1,
            vec![b(3, 3.0), b(1, 1.0), b(3, 30.0), b(2, 2.0)],
        );
        let ts: Vec<_> = s.bars.iter().map(|b| (b.ts, b.close)).collect();
        assert_eq!(ts, vec![(1, 1.0), (2, 2.0), (3, 30.0)]);
    }

    #[test]
    fn live_updates() {
        let mut v = vec![Bar::new(60, 10.0, 11.0, 9.0, 10.5, 100.0)];
        assert!(Series::apply_live(
            &mut v,
            Bar::new(60, 10.4, 12.0, 10.0, 11.5, 40.0)
        ));
        assert_eq!(v[0], Bar::new(60, 10.0, 12.0, 9.0, 11.5, 100.0));
        assert!(!Series::apply_live(
            &mut v,
            Bar::new(0, 1.0, 1.0, 1.0, 1.0, 1.0)
        ));
        assert!(Series::apply_live(
            &mut v,
            Bar::new(120, 11.5, 11.6, 11.4, 11.6, 5.0)
        ));
        assert_eq!(v.len(), 2);
        // A feed backfilling after an outage: a missing period is inserted, an older bar it
        // still holds is completed, and nothing older than the series is added.
        assert!(Series::apply_live(
            &mut v,
            Bar::new(240, 12.0, 12.0, 12.0, 12.0, 1.0)
        ));
        assert!(Series::apply_live(
            &mut v,
            Bar::new(180, 11.6, 11.9, 11.5, 11.8, 7.0)
        ));
        assert!(Series::apply_live(
            &mut v,
            Bar::new(120, 11.5, 11.7, 11.4, 11.65, 6.0)
        ));
        assert_eq!(
            v.iter().map(|b| b.ts).collect::<Vec<_>>(),
            [60, 120, 180, 240]
        );
        assert_eq!((v[1].high, v[1].close, v[1].volume), (11.7, 11.65, 6.0));
        assert!(
            !Series::apply_live(&mut v, Bar::new(180, 11.6, 11.9, 11.5, 11.8, 7.0)),
            "no change"
        );
    }

    #[test]
    fn grouping_candles_by_date_excludes_post_close_delayed_auction() {
        // Friday 27 Nov 2026: 10:00 Sydney to 16:00 Sydney + 16:12 delayed auction
        let ts_1000 = 1795734000;
        let ts_1100 = 1795737600;
        let ts_1200 = 1795741200;
        let ts_1300 = 1795744800;
        let ts_1400 = 1795748400;
        let ts_1500 = 1795752000;
        let ts_1600 = 1795755600;
        let ts_1612_delayed = 1795756320; // 12-minute delayed post-close print

        let raw = vec![
            Bar::new(ts_1000, 53.67, 54.70, 53.50, 54.65, 1000.0),
            Bar::new(ts_1100, 54.65, 54.80, 54.40, 54.67, 1000.0),
            Bar::new(ts_1200, 54.67, 54.70, 54.20, 54.31, 1000.0),
            Bar::new(ts_1300, 54.30, 54.35, 54.00, 54.09, 1000.0),
            Bar::new(ts_1400, 54.09, 54.20, 53.90, 53.98, 1000.0),
            Bar::new(ts_1500, 53.97, 54.00, 53.55, 53.61, 1000.0),
            Bar::new(ts_1600, 53.59, 53.75, 53.50, 53.60, 1000.0),
            Bar::new(ts_1612_delayed, 53.60, 53.90, 53.55, 53.87, 500.0),
        ];

        let grouped = group_candles_by_date(&raw);
        assert_eq!(
            grouped.len(),
            7,
            "Delayed 16:12 print must be deliberately excluded"
        );
        let last_bar = grouped.last().unwrap();
        assert_eq!(last_bar.ts, ts_1600);
        assert_eq!(
            last_bar.close, 53.60,
            "Close must remain at 16:00 close without absorbing delayed auction print"
        );
        assert_eq!(last_bar.high, 53.75);
        assert_eq!(last_bar.volume, 1000.0);
    }

    #[test]
    fn weekends_and_holidays_are_blank_candle_wise() {
        // Saturday 28 Nov 2026 and Sunday 29 Nov 2026 must not be trading days
        let sat = NaiveDate::from_ymd_opt(2026, 11, 28).unwrap();
        let sun = NaiveDate::from_ymd_opt(2026, 11, 29).unwrap();
        let mon = NaiveDate::from_ymd_opt(2026, 11, 30).unwrap();
        assert!(!is_session_trading_day(sat));
        assert!(!is_session_trading_day(sun));
        assert!(is_session_trading_day(mon));

        // Public holidays must not be trading days
        let good_friday = NaiveDate::from_ymd_opt(2026, 4, 3).unwrap();
        let easter_monday = NaiveDate::from_ymd_opt(2026, 4, 6).unwrap();
        let anzac_day = NaiveDate::from_ymd_opt(2026, 4, 27).unwrap();
        let christmas = NaiveDate::from_ymd_opt(2026, 12, 25).unwrap();
        assert!(!is_session_trading_day(good_friday));
        assert!(!is_session_trading_day(easter_monday));
        assert!(!is_session_trading_day(anzac_day));
        assert!(!is_session_trading_day(christmas));

        // Stray weekend bar must be deliberately excluded and never absorbed into Friday's close
        let fri_ts = 1795755600; // Friday 16:00
        let sat_ts = 1795770000; // Saturday 00:00 delayed tick
        let raw = vec![
            Bar::new(fri_ts, 53.59, 53.75, 53.50, 53.60, 1000.0),
            Bar::new(sat_ts, 53.60, 53.85, 53.55, 53.80, 200.0),
        ];
        let grouped = group_candles_by_date(&raw);
        assert_eq!(
            grouped.len(),
            1,
            "Weekend delayed tick must be deliberately excluded and never absorbed"
        );
        assert_eq!(grouped[0].ts, fri_ts);
        assert_eq!(
            grouped[0].close, 53.60,
            "Friday close must remain unpolluted"
        );
    }

    #[test]
    fn custom_daily_live_update_ignores_closing_auction_and_updates_intraday() {
        // Friday 27 Nov 2026: Custom Daily candle opened at 10:00 Sydney (1795734000)
        let ts_1000 = 1795734000;
        let mut bars = vec![Bar::new(ts_1000, 53.67, 54.70, 53.50, 54.00, 5000.0)];

        // Live quote at 14:00 Sydney on same date (1795748400)
        let ts_1400 = 1795748400;
        let live_1400 = Bar::new(ts_1400, 54.00, 55.20, 53.40, 55.10, 8000.0);
        let changed = Series::apply_live_for(Timeframe::CustomDaily, &mut bars, live_1400);
        assert!(changed);
        assert_eq!(
            bars.len(),
            1,
            "Custom daily must absorb intraday update without adding extra bar"
        );
        assert_eq!(bars[0].ts, ts_1000);
        assert_eq!(bars[0].open, 53.67);
        assert_eq!(bars[0].high, 55.20);
        assert_eq!(bars[0].low, 53.40);
        assert_eq!(bars[0].close, 55.10);
        assert_eq!(bars[0].volume, 8000.0);

        // Live quote at 16:15 Sydney closing auction print (1795756500)
        let ts_1615 = 1795756500;
        let auction_live = Bar::new(ts_1615, 55.10, 55.90, 54.90, 55.80, 12000.0);
        let changed_auction =
            Series::apply_live_for(Timeframe::CustomDaily, &mut bars, auction_live);
        assert!(
            !changed_auction,
            "Custom Daily must strictly ignore 16:00 closing auction prints"
        );
        assert_eq!(
            bars[0].close, 55.10,
            "Close must remain at 15:00 second-last candle"
        );
        assert_eq!(bars[0].high, 55.20);
    }

    #[test]
    fn monday_morning_premarket_is_deliberately_excluded() {
        // Friday 27 Nov 2026 16:00 close
        let fri_1600 = 1795755600;
        // Monday 30 Nov 2026 09:15 Sydney (premarket delay tick)
        let mon_0915 = 1795990500;

        let raw = vec![
            Bar::new(fri_1600, 53.59, 53.75, 53.50, 53.60, 1000.0),
            Bar::new(mon_0915, 53.60, 53.80, 53.55, 53.75, 300.0),
        ];

        let grouped = group_candles_by_date(&raw);
        assert_eq!(
            grouped.len(),
            1,
            "Monday pre-market delay must be deliberately excluded (never absorbed into Friday nor Monday)"
        );
        assert_eq!(grouped[0].ts, fri_1600);
        assert_eq!(
            grouped[0].close, 53.60,
            "Friday close must remain unpolluted"
        );
    }

    #[test]
    fn lookup_and_merge() {
        let mut s = Series::new("X", Timeframe::M1, vec![b(10, 1.0), b(20, 2.0), b(30, 3.0)]);
        assert_eq!(s.index_at_or_before(25), Some(1));
        assert_eq!(s.index_at_or_before(5), None);
        assert_eq!(s.lower_bound(20), 1);
        s.merge([b(30, 3.5), b(40, 4.0)]);
        assert_eq!(s.len(), 4);
        assert_eq!(s.bars[2].close, 3.5);
        s.merge([b(15, 1.5)]);
        assert_eq!(s.bars[1].ts, 15);
    }

    #[test]
    fn custom_daily_aggregation_ignores_last_hour_and_aggregates_first_to_second_last() {
        // Friday 27 Nov 2026: 7 hourly candles (10:00 to 16:00) + delayed 16:12
        let ts_1000 = 1795734000; // 10:00 (1st)
        let ts_1100 = 1795737600; // 11:00 (2nd)
        let ts_1200 = 1795741200; // 12:00 (3rd)
        let ts_1300 = 1795744800; // 13:00 (4th)
        let ts_1400 = 1795748400; // 14:00 (5th)
        let ts_1500 = 1795752000; // 15:00 (6th - second-last)
        let ts_1600 = 1795755600; // 16:00 (7th - last hour candle)

        let hourly_bars = vec![
            Bar::new(ts_1000, 53.67, 54.70, 53.50, 54.65, 1000.0),
            Bar::new(ts_1100, 54.65, 54.80, 54.40, 54.67, 1000.0),
            Bar::new(ts_1200, 54.67, 54.70, 54.20, 54.31, 1000.0),
            Bar::new(ts_1300, 54.30, 54.35, 54.00, 54.09, 1000.0),
            Bar::new(ts_1400, 54.09, 54.20, 53.90, 53.98, 1000.0),
            Bar::new(ts_1500, 53.97, 54.00, 52.82, 53.61, 1000.0), // second-last: close is 53.61
            Bar::new(ts_1600, 53.59, 56.30, 52.00, 53.87, 5000.0), // last candle: MUST BE IGNORED
        ];

        let daily_bars = aggregate_custom_daily(&hourly_bars);
        assert_eq!(
            daily_bars.len(),
            1,
            "Exactly 1 custom daily candle generated for the date"
        );

        let cd = &daily_bars[0];
        assert_eq!(cd.ts, ts_1000, "Timestamp must be session open (10:00 AM)");
        assert_eq!(cd.open, 53.67, "Open must be 10:00 AM candle open");
        assert_eq!(
            cd.high, 54.80,
            "High must be max of 10:00-15:00 (ignoring 16:00 high 56.30)"
        );
        assert_eq!(
            cd.low, 52.82,
            "Low must be min of 10:00-15:00 (ignoring 16:00 low 52.00)"
        );
        assert_eq!(
            cd.close, 53.61,
            "Close must be 15:00 PM candle close (ignoring 16:00 close 53.87)"
        );
        assert_eq!(
            cd.volume, 6000.0,
            "Volume must be sum of 10:00-15:00 (ignoring 16:00 volume 5000.0)"
        );
    }

    #[test]
    fn test_group_sessions_by_week_and_holidays() {
        let mut bars = Vec::new();
        // Generate daily bars for Australia Day week 2026:
        // Mon Jan 26 is Australia Day (closed). Tue Jan 27 to Fri Jan 30 are active (4 sessions).
        for day in 27..=30 {
            let date = NaiveDate::from_ymd_opt(2026, 1, day).unwrap();
            let syd_10am = date.and_hms_opt(10, 0, 0).unwrap();
            let ts = syd_10am.and_utc().timestamp() - 11 * 3600;
            bars.push(Bar::new(ts, 100.0, 102.0, 99.0, 101.0, 10000.0));
        }

        // Generate daily bars for regular week (Feb 2 to Feb 6 2026, 5 sessions)
        for day in 2..=6 {
            let date = NaiveDate::from_ymd_opt(2026, 2, day).unwrap();
            let syd_10am = date.and_hms_opt(10, 0, 0).unwrap();
            let ts = syd_10am.and_utc().timestamp() - 11 * 3600;
            bars.push(Bar::new(ts, 101.0, 103.0, 100.0, 102.0, 10000.0));
        }

        let weekly = group_sessions_by_week(&bars);
        assert_eq!(weekly.len(), 2);

        // Australia Day week
        assert_eq!(weekly[0].session_count, 4);
        assert_eq!(weekly[0].holidays_observed.len(), 1);
        assert!(weekly[0].holidays_observed[0].contains("Australia Day"));

        // Regular week
        assert_eq!(weekly[1].session_count, 5);
        assert_eq!(weekly[1].holidays_observed.len(), 0);

        // Unsorted daily bars should still group into daily sessions rather than misdetecting intraday.
        let mut reversed = bars.clone();
        reversed.reverse();
        let weekly_rev = group_sessions_by_week(&reversed);
        assert_eq!(weekly_rev.len(), 2);
        assert_eq!(weekly_rev[0].session_count, 4);
        assert_eq!(weekly_rev[1].session_count, 5);
    }

    #[test]
    fn holidays_algorithmic_easter_and_observed_australia_day() {
        // Easter 2024: Mar 31 -> Good Friday Mar 29, Easter Monday Apr 1
        assert_eq!(
            session_holiday_name(NaiveDate::from_ymd_opt(2024, 3, 29).unwrap()),
            Some("Good Friday")
        );
        assert_eq!(
            session_holiday_name(NaiveDate::from_ymd_opt(2024, 4, 1).unwrap()),
            Some("Easter Monday")
        );
        // Easter 2027: Mar 28 -> Good Friday Mar 26, Easter Monday Mar 29
        assert!(is_session_holiday(
            NaiveDate::from_ymd_opt(2027, 3, 26).unwrap()
        ));
        assert!(is_session_holiday(
            NaiveDate::from_ymd_opt(2027, 3, 29).unwrap()
        ));
        // Australia Day 2019: Jan 26 was Saturday -> observed Monday Jan 28
        assert_eq!(
            session_holiday_name(NaiveDate::from_ymd_opt(2019, 1, 28).unwrap()),
            Some("Australia Day")
        );
        // Guarded NaiveDate::MIN in prev_session_trading_day
        assert_eq!(prev_session_trading_day(NaiveDate::MIN), NaiveDate::MIN);
    }

    #[test]
    fn custom_daily_apply_live_normalizes_empty_and_non_10am_bars() {
        // Friday 27 Nov 2026: 10:00 Sydney = 1795734000, 11:00 = 1795737600, 14:00 = 1795748400
        let ts_1000 = 1795734000;
        let ts_1100 = 1795737600;
        let ts_1400 = 1795748400;
        let mut bars = Vec::new();
        assert!(Series::apply_live_for(
            Timeframe::CustomDaily,
            &mut bars,
            Bar::new(ts_1100, 100.0, 102.0, 99.0, 101.0, 1000.0)
        ));
        assert_eq!(bars.len(), 1);
        assert_eq!(bars[0].ts, ts_1000);

        assert!(Series::apply_live_for(
            Timeframe::CustomDaily,
            &mut bars,
            Bar::new(ts_1400, 101.0, 105.0, 100.0, 104.0, 2000.0)
        ));
        assert_eq!(bars.len(), 1);
        assert_eq!(bars[0].high, 105.0);
        assert_eq!(bars[0].close, 104.0);
    }
}
