use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::Bar;

/// Chart intervals supported by the terminal.
/// Note: `M1..=M9` MUST remain variants 0..=8 to keep wire serialization tags stable.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default, Serialize, Deserialize,
)]
pub enum Timeframe {
    #[default]
    M1,
    M2,
    M3,
    M4,
    M5,
    M6,
    M7,
    M8,
    M9,
    M10,
    M11,
    M12,
    M13,
    M14,
    M15,
    M16,
    M17,
    M18,
    M19,
    M20,
    M21,
    M22,
    M23,
    M24,
    M25,
    M26,
    M27,
    M28,
    M29,
    M30,
    M31,
    M32,
    M33,
    M34,
    M35,
    M36,
    M37,
    M38,
    M39,
    M40,
    M41,
    M42,
    M43,
    M44,
    M45,
    M46,
    M47,
    M48,
    M49,
    M50,
    M51,
    M52,
    M53,
    M54,
    M55,
    M56,
    M57,
    M58,
    M59,
    H1,
    CustomDaily,
    H6,
}

impl Timeframe {
    /// Canonical feed intervals exposed by the generic terminal renderer.
    pub const ALL: [Timeframe; 60] = [
        Timeframe::M1,
        Timeframe::M2,
        Timeframe::M3,
        Timeframe::M4,
        Timeframe::M5,
        Timeframe::M6,
        Timeframe::M7,
        Timeframe::M8,
        Timeframe::M9,
        Timeframe::M10,
        Timeframe::M11,
        Timeframe::M12,
        Timeframe::M13,
        Timeframe::M14,
        Timeframe::M15,
        Timeframe::M16,
        Timeframe::M17,
        Timeframe::M18,
        Timeframe::M19,
        Timeframe::M20,
        Timeframe::M21,
        Timeframe::M22,
        Timeframe::M23,
        Timeframe::M24,
        Timeframe::M25,
        Timeframe::M26,
        Timeframe::M27,
        Timeframe::M28,
        Timeframe::M29,
        Timeframe::M30,
        Timeframe::M31,
        Timeframe::M32,
        Timeframe::M33,
        Timeframe::M34,
        Timeframe::M35,
        Timeframe::M36,
        Timeframe::M37,
        Timeframe::M38,
        Timeframe::M39,
        Timeframe::M40,
        Timeframe::M41,
        Timeframe::M42,
        Timeframe::M43,
        Timeframe::M44,
        Timeframe::M45,
        Timeframe::M46,
        Timeframe::M47,
        Timeframe::M48,
        Timeframe::M49,
        Timeframe::M50,
        Timeframe::M51,
        Timeframe::M52,
        Timeframe::M53,
        Timeframe::M54,
        Timeframe::M55,
        Timeframe::M56,
        Timeframe::M57,
        Timeframe::M58,
        Timeframe::M59,
        Timeframe::H1,
    ];

    pub fn minutes(self) -> i64 {
        match self {
            Timeframe::CustomDaily => 360,
            Timeframe::H1 => 60,
            Timeframe::H6 => 360,
            Timeframe::M1 => 1,
            Timeframe::M2 => 2,
            Timeframe::M3 => 3,
            Timeframe::M4 => 4,
            Timeframe::M5 => 5,
            Timeframe::M6 => 6,
            Timeframe::M7 => 7,
            Timeframe::M8 => 8,
            Timeframe::M9 => 9,
            Timeframe::M10 => 10,
            Timeframe::M11 => 11,
            Timeframe::M12 => 12,
            Timeframe::M13 => 13,
            Timeframe::M14 => 14,
            Timeframe::M15 => 15,
            Timeframe::M16 => 16,
            Timeframe::M17 => 17,
            Timeframe::M18 => 18,
            Timeframe::M19 => 19,
            Timeframe::M20 => 20,
            Timeframe::M21 => 21,
            Timeframe::M22 => 22,
            Timeframe::M23 => 23,
            Timeframe::M24 => 24,
            Timeframe::M25 => 25,
            Timeframe::M26 => 26,
            Timeframe::M27 => 27,
            Timeframe::M28 => 28,
            Timeframe::M29 => 29,
            Timeframe::M30 => 30,
            Timeframe::M31 => 31,
            Timeframe::M32 => 32,
            Timeframe::M33 => 33,
            Timeframe::M34 => 34,
            Timeframe::M35 => 35,
            Timeframe::M36 => 36,
            Timeframe::M37 => 37,
            Timeframe::M38 => 38,
            Timeframe::M39 => 39,
            Timeframe::M40 => 40,
            Timeframe::M41 => 41,
            Timeframe::M42 => 42,
            Timeframe::M43 => 43,
            Timeframe::M44 => 44,
            Timeframe::M45 => 45,
            Timeframe::M46 => 46,
            Timeframe::M47 => 47,
            Timeframe::M48 => 48,
            Timeframe::M49 => 49,
            Timeframe::M50 => 50,
            Timeframe::M51 => 51,
            Timeframe::M52 => 52,
            Timeframe::M53 => 53,
            Timeframe::M54 => 54,
            Timeframe::M55 => 55,
            Timeframe::M56 => 56,
            Timeframe::M57 => 57,
            Timeframe::M58 => 58,
            Timeframe::M59 => 59,
        }
    }

    /// Nominal duration in seconds.
    pub fn seconds(self) -> i64 {
        self.minutes() * 60
    }

    pub fn label(self) -> &'static str {
        match self {
            Timeframe::CustomDaily => "Custom Daily",
            Timeframe::H1 => "1h",
            Timeframe::H6 => "6h",
            Timeframe::M1 => "1m",
            Timeframe::M2 => "2m",
            Timeframe::M3 => "3m",
            Timeframe::M4 => "4m",
            Timeframe::M5 => "5m",
            Timeframe::M6 => "6m",
            Timeframe::M7 => "7m",
            Timeframe::M8 => "8m",
            Timeframe::M9 => "9m",
            Timeframe::M10 => "10m",
            Timeframe::M11 => "11m",
            Timeframe::M12 => "12m",
            Timeframe::M13 => "13m",
            Timeframe::M14 => "14m",
            Timeframe::M15 => "15m",
            Timeframe::M16 => "16m",
            Timeframe::M17 => "17m",
            Timeframe::M18 => "18m",
            Timeframe::M19 => "19m",
            Timeframe::M20 => "20m",
            Timeframe::M21 => "21m",
            Timeframe::M22 => "22m",
            Timeframe::M23 => "23m",
            Timeframe::M24 => "24m",
            Timeframe::M25 => "25m",
            Timeframe::M26 => "26m",
            Timeframe::M27 => "27m",
            Timeframe::M28 => "28m",
            Timeframe::M29 => "29m",
            Timeframe::M30 => "30m",
            Timeframe::M31 => "31m",
            Timeframe::M32 => "32m",
            Timeframe::M33 => "33m",
            Timeframe::M34 => "34m",
            Timeframe::M35 => "35m",
            Timeframe::M36 => "36m",
            Timeframe::M37 => "37m",
            Timeframe::M38 => "38m",
            Timeframe::M39 => "39m",
            Timeframe::M40 => "40m",
            Timeframe::M41 => "41m",
            Timeframe::M42 => "42m",
            Timeframe::M43 => "43m",
            Timeframe::M44 => "44m",
            Timeframe::M45 => "45m",
            Timeframe::M46 => "46m",
            Timeframe::M47 => "47m",
            Timeframe::M48 => "48m",
            Timeframe::M49 => "49m",
            Timeframe::M50 => "50m",
            Timeframe::M51 => "51m",
            Timeframe::M52 => "52m",
            Timeframe::M53 => "53m",
            Timeframe::M54 => "54m",
            Timeframe::M55 => "55m",
            Timeframe::M56 => "56m",
            Timeframe::M57 => "57m",
            Timeframe::M58 => "58m",
            Timeframe::M59 => "59m",
        }
    }

    pub fn is_intraday(self) -> bool {
        !matches!(self, Timeframe::CustomDaily)
    }

    /// Start of the bucket containing `ts` (in UTC seconds).
    pub fn bucket_start(self, ts: i64) -> i64 {
        match self {
            Timeframe::CustomDaily => {
                if let Some(syd) = crate::bar::utc_to_sydney_time(ts) {
                    let date = syd.date_naive();
                    if let Some(syd_10am) = date.and_hms_opt(10, 0, 0) {
                        return syd_10am.and_utc().timestamp()
                            - syd.offset().local_minus_utc() as i64;
                    }
                }
                ts.div_euclid(self.seconds()) * self.seconds()
            }
            Timeframe::H1 => ts.div_euclid(self.seconds()) * self.seconds(),
            _ => ts.div_euclid(self.seconds()) * self.seconds(),
        }
    }

    /// Aggregate bars into this timeframe bucket.
    pub fn resample(self, bars: &[Bar]) -> Vec<Bar> {
        if self == Timeframe::CustomDaily {
            return crate::bar::aggregate_custom_daily(bars);
        }
        if self == Timeframe::M1 {
            return bars.to_vec();
        }
        let mut out: Vec<Bar> = Vec::with_capacity(bars.len() / (self.minutes() as usize) + 1);
        for b in bars {
            let start = self.bucket_start(b.ts);
            match out.last_mut() {
                Some(cur) if cur.ts == start => {
                    cur.high = cur.high.max(b.high);
                    cur.low = cur.low.min(b.low);
                    cur.close = b.close;
                    cur.volume += b.volume;
                }
                _ => out.push(Bar { ts: start, ..*b }),
            }
        }
        out
    }
}

impl fmt::Display for Timeframe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

impl FromStr for Timeframe {
    type Err = String;

    /// Accepts interval spellings: `1h`, `60m`, `1m`..`9m`.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let t = s.trim().to_ascii_lowercase();
        let numeric = t
            .strip_suffix("min")
            .or_else(|| t.strip_suffix('m'))
            .and_then(|v| v.parse::<usize>().ok());
        if let Some(minutes) = numeric.and_then(|m| {
            Timeframe::ALL
                .iter()
                .copied()
                .find(|tf| tf.minutes() as usize == m)
        }) {
            return Ok(minutes);
        }
        match t.as_str() {
            "custom daily" | "customdaily" | "cdaily" | "cd" | "1d" | "d" | "daily" => {
                Ok(Timeframe::CustomDaily)
            }
            "1h" | "60m" | "60" | "h" | "1hour" | "1hr" | "h1" => Ok(Timeframe::H1),
            "6h" | "360m" | "360" | "6hour" | "6hr" | "h6" => Ok(Timeframe::H6),
            "1" | "1m" | "1min" => Ok(Timeframe::M1),
            "2" | "2m" | "2min" => Ok(Timeframe::M2),
            "3" | "3m" | "3min" => Ok(Timeframe::M3),
            "4" | "4m" | "4min" => Ok(Timeframe::M4),
            "5" | "5m" | "5min" => Ok(Timeframe::M5),
            "6" | "6m" | "6min" => Ok(Timeframe::M6),
            "7" | "7m" | "7min" => Ok(Timeframe::M7),
            "8" | "8m" | "8min" => Ok(Timeframe::M8),
            "9" | "9m" | "9min" => Ok(Timeframe::M9),
            "14" | "14m" | "14min" => Ok(Timeframe::M14),
            "19" | "19m" | "19min" => Ok(Timeframe::M19),
            "29" | "29m" | "29min" => Ok(Timeframe::M29),
            "44" | "44m" | "44min" => Ok(Timeframe::M44),
            "49" | "49m" | "49min" => Ok(Timeframe::M49),
            "59" | "59m" | "59min" => Ok(Timeframe::M59),
            _ => Err(format!("unknown interval: {s}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_intervals() {
        assert_eq!("1h".parse::<Timeframe>().unwrap(), Timeframe::H1);
        assert_eq!("60m".parse::<Timeframe>().unwrap(), Timeframe::H1);
        assert_eq!("1m".parse::<Timeframe>().unwrap(), Timeframe::M1);
        assert_eq!("2m".parse::<Timeframe>().unwrap(), Timeframe::M2);
        assert_eq!("3m".parse::<Timeframe>().unwrap(), Timeframe::M3);
        assert_eq!("4m".parse::<Timeframe>().unwrap(), Timeframe::M4);
        assert_eq!("5m".parse::<Timeframe>().unwrap(), Timeframe::M5);
        assert_eq!("6m".parse::<Timeframe>().unwrap(), Timeframe::M6);
        assert_eq!("7m".parse::<Timeframe>().unwrap(), Timeframe::M7);
        assert_eq!("8m".parse::<Timeframe>().unwrap(), Timeframe::M8);
        assert_eq!("9m".parse::<Timeframe>().unwrap(), Timeframe::M9);
        assert_eq!("14m".parse::<Timeframe>().unwrap(), Timeframe::M14);
        assert_eq!("19m".parse::<Timeframe>().unwrap(), Timeframe::M19);
        assert_eq!("29m".parse::<Timeframe>().unwrap(), Timeframe::M29);
        assert_eq!("44m".parse::<Timeframe>().unwrap(), Timeframe::M44);
        assert_eq!("59m".parse::<Timeframe>().unwrap(), Timeframe::M59);
        assert_eq!("360m".parse::<Timeframe>().unwrap(), Timeframe::H6);
        assert!("12x".parse::<Timeframe>().is_err());
    }

    #[test]
    fn interval_buckets() {
        assert_eq!(Timeframe::M3.bucket_start(185), 180);
        assert_eq!(Timeframe::M5.bucket_start(305), 300);
        assert_eq!(Timeframe::M7.bucket_start(425), 420);
        assert_eq!(Timeframe::M9.bucket_start(545), 540);
        assert_eq!(Timeframe::M14.bucket_start(845), 840);
        assert_eq!(Timeframe::H6.bucket_start(21_601), 21_600);

        // Custom daily on Friday 27 Nov 2026: 14:00 Sydney tick (1795748400) -> 10:00 Sydney (1795734000)
        let ts_1400 = 1795748400;
        let ts_1000 = 1795734000;
        assert_eq!(Timeframe::CustomDaily.bucket_start(ts_1400), ts_1000);
    }

    #[test]
    fn resample_1min_to_3min() {
        let bars: Vec<Bar> = (0..9)
            .map(|i| {
                Bar::new(
                    i * 60,
                    i as f64,
                    i as f64 + 1.0,
                    i as f64 - 1.0,
                    i as f64 + 0.5,
                    10.0,
                )
            })
            .collect();
        let resampled = Timeframe::M3.resample(&bars);
        assert_eq!(resampled.len(), 3);
        assert_eq!(resampled[0].ts, 0);
        assert_eq!(resampled[0].open, 0.0);
        assert_eq!(resampled[0].close, 2.5);
        assert_eq!(resampled[0].volume, 30.0);
        assert_eq!(resampled[1].ts, 180);
    }
}
