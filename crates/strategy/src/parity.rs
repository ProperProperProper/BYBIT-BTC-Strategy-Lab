//! Machine-readable audit artifacts shared by replay and paper consumers.

use crate::model::{BacktestResult, Trade};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use tr_core::Bar;

/// The three result domains are intentionally separate.  A result from one
/// domain must never be silently presented as evidence from another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResultLedgerKind {
    InSample,
    ChronologicalValidation,
    LivePaper,
}

impl ResultLedgerKind {
    pub const fn file_name(self) -> &'static str {
        match self {
            Self::InSample => "in_sample.json",
            Self::ChronologicalValidation => "chronological_validation.json",
            Self::LivePaper => "live_paper.json",
        }
    }
}

/// Provenance attached to one result ledger.  `scored_*` describes the bars
/// used for the reported result; source bounds include any indicator warmup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResultLedgerMetadata {
    pub schema_version: u32,
    pub ledger_kind: ResultLedgerKind,
    pub run_id: String,
    pub candidate_fingerprint: String,
    pub symbol: String,
    pub interval_minutes: usize,
    pub source_start_ts: Option<i64>,
    pub source_end_ts: Option<i64>,
    pub scored_start_ts: Option<i64>,
    pub scored_end_ts: Option<i64>,
    pub source_data_hash: String,
    pub created_at_ts: i64,
    /// The validation ledger may refer to the in-sample run that generated
    /// its candidate, but it owns an independent result and data range.
    pub parent_run_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResultLedger {
    pub metadata: ResultLedgerMetadata,
    pub result: BacktestResult,
    pub execution_ledger: Vec<ExecutionLedgerRow>,
}

impl ResultLedger {
    pub fn from_result(
        metadata: ResultLedgerMetadata,
        result: BacktestResult,
        initial_balance: f64,
    ) -> Result<Self, String> {
        let ledger = Self {
            metadata,
            execution_ledger: execution_ledger(&result, initial_balance),
            result,
        };
        ledger.validate()?;
        Ok(ledger)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.metadata.run_id.trim().is_empty()
            || self.metadata.candidate_fingerprint.trim().is_empty()
        {
            return Err("result ledger identity is incomplete".into());
        }
        if self.metadata.symbol != self.result.symbol
            || self.metadata.interval_minutes != self.result.interval
        {
            return Err("result ledger identity does not match result".into());
        }
        if let (Some(start), Some(end)) =
            (self.metadata.scored_start_ts, self.metadata.scored_end_ts)
            && start >= end
        {
            return Err("result ledger scored range is not chronological".into());
        }
        if let (Some(start), Some(end)) =
            (self.metadata.source_start_ts, self.metadata.source_end_ts)
            && start >= end
        {
            return Err("result ledger source range is not chronological".into());
        }
        if self.execution_ledger.iter().any(|row| {
            !row.fill_price.is_finite() || !row.quantity.is_finite() || !row.balance.is_finite()
        }) {
            return Err("result ledger contains non-finite execution data".into());
        }
        Ok(())
    }
}

/// Validate that the ledgers remain distinct and chronologically ordered.
/// Equal or overlapping validation/paper windows are rejected as provenance
/// ambiguity, not repaired by relabelling a result.
pub fn validate_result_ledger_separation(ledgers: &[ResultLedger]) -> Result<(), String> {
    let mut seen = std::collections::HashSet::new();
    for ledger in ledgers {
        ledger.validate()?;
        if !seen.insert(ledger.metadata.ledger_kind) {
            return Err("duplicate result ledger kind".into());
        }
    }
    let validation = ledgers
        .iter()
        .find(|l| l.metadata.ledger_kind == ResultLedgerKind::ChronologicalValidation);
    let paper = ledgers
        .iter()
        .find(|l| l.metadata.ledger_kind == ResultLedgerKind::LivePaper);
    if let (Some(validation), Some(paper)) = (validation, paper)
        && let (Some(validation_end), Some(paper_start)) = (
            validation.metadata.scored_end_ts,
            paper.metadata.scored_start_ts,
        )
        && paper_start < validation_end
    {
        return Err("live-paper ledger starts before chronological validation ends".into());
    }
    Ok(())
}

/// One immutable execution record. `campaign_id` keeps all fills belonging to
/// one position together.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecutionLedgerRow {
    pub campaign_id: String,
    pub signal_time: i64,
    pub eligible_fill_time: i64,
    /// Quote-side data is optional because legacy candle-only replays do not
    /// have a contemporaneous BBO. Never substitute the fill price here.
    pub bid: Option<f64>,
    pub ask: Option<f64>,
    pub fill_price: f64,
    pub quantity: f64,
    pub entry_fee: f64,
    pub exit_fee: f64,
    pub funding: f64,
    /// Funding is currently a run-level replay total, not a fill-attributed
    /// cashflow. Consumers must reject promotion while this is false.
    pub funding_attributed: bool,
    pub quote_attributed: bool,
    pub exit_reason: String,
    pub balance: f64,
    pub position_qty_after: f64,
}

/// Per-run integrity facts.  `valid` is deliberately fail-closed: callers
/// must not promote a replay whose one-minute source is incomplete.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataIntegrityReport {
    pub valid: bool,
    pub interval_seconds: i64,
    pub input_rows: usize,
    pub duplicate_timestamps: Vec<i64>,
    pub missing_minutes: Vec<i64>,
    pub warmup_start: Option<i64>,
    pub scored_start: Option<i64>,
    pub scored_end: Option<i64>,
    pub forming_bucket_excluded: bool,
    pub timestamps_monotonic: bool,
    pub finite_timestamps: bool,
    /// One-minute rows with non-finite or impossible OHLCV values.
    pub invalid_rows: Vec<i64>,
}

/// Immutable, machine-readable evidence for one causal replay.  This is kept
/// separate from the performance summary so old summaries remain readable and
/// new runs cannot silently lose their data provenance.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReplayManifest {
    pub schema_version: u32,
    pub run_id: String,
    pub symbol: String,
    pub interval_minutes: usize,
    pub source_interval_seconds: i64,
    pub warmup_start_ts: Option<i64>,
    pub scored_start_ts: Option<i64>,
    pub scored_end_ts: Option<i64>,
    pub source_first_ts: Option<i64>,
    pub source_last_ts: Option<i64>,
    pub input_rows: usize,
    pub scored_rows: usize,
    pub scored_interval_rows: usize,
    pub expected_scored_rows: usize,
    pub data_hash: String,
    pub integrity: DataIntegrityReport,
    pub taker_fee_rate: f64,
    pub maker_fee_rate: f64,
    pub slippage_bps: f64,
    pub funding_event_count: usize,
    pub funding_pnl: f64,
    pub candidate_count: usize,
    pub completed_trades: usize,
    pub entry_campaigns: usize,
    pub created_at_ts: i64,
}

/// Result of comparing two execution ledgers.  A mismatch is explicit and
/// never reduced to a rounded PnL comparison.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LedgerParityReport {
    pub equal: bool,
    pub compared_rows: usize,
    pub left_hash: String,
    pub right_hash: String,
    pub mismatches: Vec<String>,
}

fn stable_hash<T: serde::Serialize>(value: &T) -> String {
    use sha2::{Digest, Sha256};
    let bytes = serde_json::to_vec(value).unwrap_or_default();
    let digest = Sha256::digest(&bytes);
    format!("{digest:x}")
}

/// Builds provenance from the exact bars supplied to the replay.  `scored_end`
/// is exclusive, matching the backtest API.  The five-day requirement is
/// represented in the manifest and integrity validity, not inferred from PnL.
#[allow(clippy::too_many_arguments)]
pub fn build_replay_manifest(
    result: &BacktestResult,
    run_id: &str,
    source_bars: &[Bar],
    scored_bars: &[Bar],
    warmup_start_ts: Option<i64>,
    scored_start_ts: Option<i64>,
    scored_end_ts: Option<i64>,
    candidate_count: usize,
    funding_event_count: usize,
    slippage_bps: f64,
) -> ReplayManifest {
    let timestamps: Vec<i64> = source_bars.iter().map(|b| b.ts).collect();
    let integrity =
        inspect_one_minute_bars(source_bars, warmup_start_ts, scored_start_ts, scored_end_ts);
    let scored_rows = source_bars
        .iter()
        .filter(|b| {
            scored_start_ts.is_none_or(|s| b.ts >= s) && scored_end_ts.is_none_or(|e| b.ts < e)
        })
        .count();
    let expected_scored_rows = scored_start_ts
        .zip(scored_end_ts)
        .map(|(s, e)| ((e - s).max(0) / 60) as usize)
        .unwrap_or(0);
    ReplayManifest {
        schema_version: 1,
        run_id: run_id.to_string(),
        symbol: result.symbol.clone(),
        interval_minutes: result.interval,
        source_interval_seconds: 60,
        warmup_start_ts,
        scored_start_ts,
        scored_end_ts,
        source_first_ts: timestamps.first().copied(),
        source_last_ts: timestamps.last().copied(),
        input_rows: source_bars.len(),
        scored_rows,
        scored_interval_rows: scored_bars
            .iter()
            .filter(|b| {
                scored_start_ts.is_none_or(|s| b.ts >= s) && scored_end_ts.is_none_or(|e| b.ts < e)
            })
            .count(),
        expected_scored_rows,
        data_hash: stable_hash(&source_bars),
        integrity,
        taker_fee_rate: tr_data::TAKER_FEE_RATE,
        maker_fee_rate: tr_data::MAKER_FEE_RATE,
        slippage_bps,
        funding_event_count,
        funding_pnl: result.funding_pnl,
        candidate_count,
        completed_trades: result.total_trades,
        entry_campaigns: result.entry_campaign_count(),
        created_at_ts: chrono::Utc::now().timestamp(),
    }
}

pub fn compare_execution_ledgers(
    left: &[ExecutionLedgerRow],
    right: &[ExecutionLedgerRow],
) -> LedgerParityReport {
    let left_hash = stable_hash(&left);
    let right_hash = stable_hash(&right);
    let mut mismatches = Vec::new();
    if left.len() != right.len() {
        mismatches.push(format!("row_count:{}!={}", left.len(), right.len()));
    }
    for (idx, (a, b)) in left.iter().zip(right.iter()).enumerate() {
        if a.campaign_id != b.campaign_id
            || a.signal_time != b.signal_time
            || a.eligible_fill_time != b.eligible_fill_time
        {
            mismatches.push(format!("row[{idx}].identity"));
        }
        for (name, x, y) in [
            ("fill_price", a.fill_price, b.fill_price),
            ("quantity", a.quantity, b.quantity),
            ("entry_fee", a.entry_fee, b.entry_fee),
            ("exit_fee", a.exit_fee, b.exit_fee),
            ("funding", a.funding, b.funding),
            ("balance", a.balance, b.balance),
        ] {
            if !x.is_finite() || !y.is_finite() || (x - y).abs() > 1e-9 {
                mismatches.push(format!("row[{idx}].{name}"));
            }
        }
        if a.exit_reason != b.exit_reason || a.position_qty_after != b.position_qty_after {
            mismatches.push(format!("row[{idx}].state"));
        }
        if a.bid != b.bid
            || a.ask != b.ask
            || a.funding_attributed != b.funding_attributed
            || a.quote_attributed != b.quote_attributed
        {
            mismatches.push(format!("row[{idx}].attribution"));
        }
    }
    LedgerParityReport {
        equal: mismatches.is_empty(),
        compared_rows: left.len().min(right.len()),
        left_hash,
        right_hash,
        mismatches,
    }
}

/// Compares complete result ledgers using the same initial balance used by
/// both engines.  Callers should persist the returned report alongside the
/// replay manifest; a summary PnL comparison alone is not sufficient.
pub fn compare_backtest_paper_results(
    backtest: &BacktestResult,
    paper: &BacktestResult,
    initial_balance: f64,
) -> LedgerParityReport {
    compare_execution_ledgers(
        &execution_ledger(backtest, initial_balance),
        &execution_ledger(paper, initial_balance),
    )
}

pub fn inspect_one_minute_source(
    timestamps: &[i64],
    warmup_start: Option<i64>,
    scored_start: Option<i64>,
    scored_end: Option<i64>,
) -> DataIntegrityReport {
    let mut sorted = timestamps.to_vec();
    sorted.sort_unstable();
    let mut duplicates = Vec::new();
    let mut seen = BTreeSet::new();
    for ts in &sorted {
        if !seen.insert(*ts) {
            duplicates.push(*ts);
        }
    }
    let mut missing = Vec::new();
    let mut misaligned = false;
    let timestamps_monotonic = timestamps.windows(2).all(|pair| pair[0] < pair[1]);
    let finite_timestamps = timestamps.iter().all(|ts| *ts >= 0);
    if sorted.iter().any(|ts| ts.rem_euclid(60) != 0) {
        misaligned = true;
    }
    for pair in sorted.windows(2) {
        if pair[1] > pair[0] + 60 {
            for ts in ((pair[0] + 60)..pair[1]).step_by(60) {
                missing.push(ts);
            }
        }
    }
    // A range declaration beyond the final completed source minute means the
    // evidence is stale/truncated.  Do not let a short cache silently score a
    // smaller window than the manifest claims.
    let scored_range_is_available = scored_start.zip(scored_end).is_none_or(|(start, end)| {
        sorted.first().is_some_and(|first| *first <= start)
            && sorted.last().is_some_and(|last| *last >= end - 60)
    }) && warmup_start
        .is_none_or(|w| sorted.first().is_some_and(|first| *first <= w));
    DataIntegrityReport {
        valid: !sorted.is_empty()
            && duplicates.is_empty()
            && missing.is_empty()
            && !misaligned
            && timestamps_monotonic
            && finite_timestamps
            && scored_range_is_available
            && scored_start
                .zip(scored_end)
                .is_none_or(|(start, end)| start < end),
        interval_seconds: 60,
        input_rows: timestamps.len(),
        duplicate_timestamps: duplicates,
        missing_minutes: missing,
        warmup_start,
        scored_start,
        scored_end,
        // The canonical resolver removes the forming aggregate before replay.
        forming_bucket_excluded: true,
        timestamps_monotonic,
        finite_timestamps,
        invalid_rows: Vec::new(),
    }
}

/// Audits the actual persisted one-minute candles, not only their timestamps.
/// A timestamp-clean series with NaN, inverted, or negative-volume rows is not
/// valid research input and must fail closed before aggregation.
pub fn inspect_one_minute_bars(
    bars: &[Bar],
    warmup_start: Option<i64>,
    scored_start: Option<i64>,
    scored_end: Option<i64>,
) -> DataIntegrityReport {
    let mut report = inspect_one_minute_source(
        &bars.iter().map(|bar| bar.ts).collect::<Vec<_>>(),
        warmup_start,
        scored_start,
        scored_end,
    );
    report.invalid_rows = bars
        .iter()
        .filter(|bar| {
            !bar.open.is_finite()
                || !bar.high.is_finite()
                || !bar.low.is_finite()
                || !bar.close.is_finite()
                || !bar.volume.is_finite()
                || bar.open <= 0.0
                || bar.high <= 0.0
                || bar.low <= 0.0
                || bar.close <= 0.0
                || bar.high < bar.low
                || bar.high < bar.open
                || bar.high < bar.close
                || bar.low > bar.open
                || bar.low > bar.close
                || bar.volume < 0.0
        })
        .map(|bar| bar.ts)
        .collect();
    report.valid &= report.invalid_rows.is_empty();
    report
}

fn ts(value: &str) -> i64 {
    value
        .parse::<i64>()
        .ok()
        .or_else(|| {
            chrono::DateTime::parse_from_rfc3339(value)
                .ok()
                .map(|dt| dt.timestamp())
        })
        .unwrap_or(0)
}

/// Converts the canonical trade ledger into stable JSON-ready audit rows.
/// Costs are allocated once: entry cost on the first fill and exit cost on the
/// corresponding exit row. Legacy trades without a persisted signal timestamp
/// are marked with `signal_time = 0`; callers must reject those rows rather than
/// accepting an interval-based reconstruction as evidence.
pub fn execution_ledger(result: &BacktestResult, initial_balance: f64) -> Vec<ExecutionLedgerRow> {
    let mut balance = initial_balance;
    let mut positions = std::collections::HashMap::<String, f64>::new();
    let mut campaign_totals = std::collections::HashMap::<String, f64>::new();
    let mut funding_applied = false;
    for trade in &result.trades {
        if trade.reason == "ENTRY" {
            continue;
        }
        let id = format!("{}@{}", trade.entry_time, trade.entry_price.to_bits());
        *campaign_totals.entry(id).or_default() += trade.qty;
    }
    result
        .trades
        .iter()
        .map(|trade: &Trade| {
            let id = format!("{}@{}", trade.entry_time, trade.entry_price.to_bits());
            let is_entry = trade.reason == "ENTRY";
            let prior = positions
                .get(&id)
                .copied()
                .unwrap_or_else(|| campaign_totals.get(&id).copied().unwrap_or(0.0));
            let after = if is_entry {
                prior.max(trade.qty)
            } else {
                (prior - trade.qty).max(0.0)
            };
            let signal_time = trade
                .strategy_snapshot
                .as_ref()
                .and_then(|s| s.signal_time)
                .unwrap_or(0);
            let funding_row = !funding_applied;
            let funding = if funding_row {
                funding_applied = true;
                result.funding_pnl
            } else {
                0.0
            };
            balance += trade.net_pnl + funding;
            positions.insert(id.clone(), after);
            let cost = trade.costs.max(0.0);
            ExecutionLedgerRow {
                campaign_id: id,
                signal_time,
                eligible_fill_time: if is_entry {
                    ts(&trade.entry_time)
                } else {
                    ts(&trade.exit_time)
                },
                bid: None,
                ask: None,
                fill_price: if is_entry {
                    trade.entry_price
                } else {
                    trade.exit_price
                },
                quantity: trade.qty,
                entry_fee: if is_entry { cost } else { 0.0 },
                exit_fee: if !is_entry { cost } else { 0.0 },
                funding,
                // Funding is allocated once per run on the first row and
                // included in the running balance.
                funding_attributed: funding_row,
                quote_attributed: false,
                exit_reason: trade.reason.clone(),
                balance,
                position_qty_after: after,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{StrategyParams, Trade};

    #[test]
    fn execution_ledger_applies_funding_once_and_does_not_double_count_costs() {
        let result = BacktestResult {
            symbol: "BTCUSDT".into(),
            interval: 35,
            params: StrategyParams::default(),
            trades: vec![
                Trade {
                    entry_time: "2026-01-01T00:00:00Z".into(),
                    exit_time: "2026-01-01T01:00:00Z".into(),
                    entry_price: 100.0,
                    exit_price: 102.0,
                    qty: 1.0,
                    gross_pnl: 2.0,
                    costs: 0.25,
                    net_pnl: 1.75,
                    return_pct: 1.75,
                    reason: "TAKE_PROFIT".into(),
                    strategy_snapshot: None,
                },
                Trade {
                    entry_time: "1767229200".into(),
                    exit_time: "1767232800".into(),
                    entry_price: 102.0,
                    exit_price: 103.0,
                    qty: 1.0,
                    gross_pnl: 1.0,
                    costs: 0.20,
                    net_pnl: 0.80,
                    return_pct: 0.80,
                    reason: "TAKE_PROFIT".into(),
                    strategy_snapshot: None,
                },
            ],
            total_return_pct: 2.05,
            win_rate: 100.0,
            profit_factor: 0.0,
            max_drawdown: 0.0,
            total_trades: 2,
            sharpe: 0.0,
            ending_equity: 102.05,
            funding_pnl: -0.50,
            opportunity_count: 0,
        };
        let rows = execution_ledger(&result, 100.0);
        assert_eq!(rows.len(), 2);
        assert!(rows[0].eligible_fill_time > 0);
        assert!((rows[0].funding - (-0.50)).abs() < 1e-12);
        assert!(rows[0].funding_attributed);
        assert_eq!(rows[1].funding, 0.0);
        assert!(!rows[1].funding_attributed);
        assert!((rows[0].entry_fee + rows[0].exit_fee - 0.25).abs() < 1e-12);
        assert!((rows[1].balance - 102.05).abs() < 1e-12);

        let mut nan_rows = rows.clone();
        nan_rows[0].balance = f64::NAN;
        let report = compare_execution_ledgers(&rows, &nan_rows);
        assert!(!report.equal);
        assert!(report.mismatches.contains(&"row[0].balance".to_string()));
    }

    #[test]
    fn result_ledgers_are_separate_and_chronological() {
        let result = BacktestResult {
            symbol: "BTCUSDT".into(),
            interval: 35,
            params: StrategyParams::default(),
            trades: Vec::new(),
            total_return_pct: 0.0,
            win_rate: 0.0,
            profit_factor: 0.0,
            max_drawdown: 0.0,
            total_trades: 0,
            sharpe: 0.0,
            ending_equity: 100.0,
            funding_pnl: 0.0,
            opportunity_count: 1,
        };
        let metadata =
            |kind: ResultLedgerKind, run_id: &str, start: i64, end: i64| ResultLedgerMetadata {
                schema_version: 1,
                ledger_kind: kind,
                run_id: run_id.into(),
                candidate_fingerprint: "candidate-1".into(),
                symbol: "BTCUSDT".into(),
                interval_minutes: 35,
                source_start_ts: Some(start),
                source_end_ts: Some(end),
                scored_start_ts: Some(start),
                scored_end_ts: Some(end),
                source_data_hash: format!("hash-{run_id}"),
                created_at_ts: end,
                parent_run_id: None,
            };
        let in_sample = ResultLedger::from_result(
            metadata(ResultLedgerKind::InSample, "is", 0, 100),
            result.clone(),
            100.0,
        )
        .unwrap();
        let validation = ResultLedger::from_result(
            metadata(ResultLedgerKind::ChronologicalValidation, "cv", 100, 200),
            result.clone(),
            100.0,
        )
        .unwrap();
        let paper = ResultLedger::from_result(
            metadata(ResultLedgerKind::LivePaper, "paper", 200, 300),
            result,
            100.0,
        )
        .unwrap();
        assert!(validate_result_ledger_separation(&[in_sample, validation, paper]).is_ok());
    }

    #[test]
    fn result_ledger_rejects_overlapping_live_paper_window() {
        let result = BacktestResult {
            symbol: "BTCUSDT".into(),
            interval: 35,
            params: StrategyParams::default(),
            trades: Vec::new(),
            total_return_pct: 0.0,
            win_rate: 0.0,
            profit_factor: 0.0,
            max_drawdown: 0.0,
            total_trades: 0,
            sharpe: 0.0,
            ending_equity: 100.0,
            funding_pnl: 0.0,
            opportunity_count: 0,
        };
        let meta = |kind| ResultLedgerMetadata {
            schema_version: 1,
            ledger_kind: kind,
            run_id: format!("{kind:?}"),
            candidate_fingerprint: "candidate-1".into(),
            symbol: "BTCUSDT".into(),
            interval_minutes: 35,
            source_start_ts: Some(0),
            source_end_ts: Some(200),
            scored_start_ts: Some(0),
            scored_end_ts: Some(200),
            source_data_hash: "hash".into(),
            created_at_ts: 200,
            parent_run_id: None,
        };
        let validation = ResultLedger::from_result(
            ResultLedgerMetadata {
                scored_end_ts: Some(100),
                source_end_ts: Some(100),
                ..meta(ResultLedgerKind::ChronologicalValidation)
            },
            result.clone(),
            100.0,
        )
        .unwrap();
        let paper =
            ResultLedger::from_result(meta(ResultLedgerKind::LivePaper), result, 100.0).unwrap();
        assert!(validate_result_ledger_separation(&[validation, paper]).is_err());
    }
}
