//! Export the canonical, offline per-decision training ledger.
//!
//! This example is deliberately read-only. It accepts a copied `bars.sqlite3`
//! snapshot and one staged-backtest report; it never opens state, paper, or
//! live-execution databases. Trade attribution is keyed only by the persisted
//! `strategy_snapshot.signal_time` and therefore fails closed when that field
//! is absent.

use anyhow::{Context, Result, bail};
use chrono::{TimeZone, Utc};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    env,
    fs::File,
    io::{BufWriter, Write},
    path::{Path, PathBuf},
};
use tr_core::Bar;
use tr_data::PRODUCTION_STRATEGY_INTERVAL_MINUTES;
use tr_strategy::{
    JepaState, StagedBacktestReport, Trade, TradeDirection, completed_features, forecast,
    observe_completed,
};

#[derive(Debug, Serialize)]
struct Decision {
    schema_version: &'static str,
    episode_id: String,
    symbol: String,
    venue: &'static str,
    timeframe: &'static str,
    decision_ts: i64,
    decision_at: String,
    observation_start_ts: i64,
    observation_end_ts: i64,
    label_horizon_end_ts: i64,
    jepa: JepaRef,
    strategy: StrategyRef,
    label: Label,
    outcomes: Vec<Outcome>,
    provenance: Provenance,
}

#[derive(Debug, Serialize)]
struct JepaRef {
    feature_set_id: &'static str,
    event_at: String,
    available_at: String,
    causal: bool,
    values: [f64; 11],
    regime: String,
    forecast: serde_json::Value,
}
#[derive(Debug, Serialize)]
struct StrategyRef {
    candidate_id: String,
    entry_signal: bool,
    direction: &'static str,
    params: serde_json::Value,
}
#[derive(Debug, Serialize)]
struct Label {
    action: &'static str,
    size_pct: f64,
    stop_loss_pct: f64,
    take_profit_pct: f64,
    rationale: String,
    label_method: &'static str,
    label_horizon: &'static str,
}
#[derive(Debug, Serialize)]
struct Outcome {
    trade_id: String,
    entry_time: String,
    entry_price: f64,
    exit_time: String,
    exit_price: f64,
    qty: f64,
    gross_pnl: f64,
    costs: f64,
    net_pnl: f64,
    return_pct: f64,
    reason: String,
}
#[derive(Debug, Serialize)]
struct Provenance {
    source_report: String,
    source_report_sha256: String,
    candle_data_hash: String,
    generator_version: String,
    strategy_spec_hash: String,
    full_window_candidate_id: String,
    completed_candles_only: bool,
    next_candle_execution: bool,
    fees_included: bool,
    shared_order_engine: bool,
}

#[derive(Debug, Serialize)]
struct RefinementArtifact {
    schema_version: &'static str,
    source_report: String,
    source_report_sha256: String,
    symbol: String,
    interval_minutes: usize,
    generator_version: String,
    strategy_spec_hash: String,
    generation_seed: u64,
    risk_refinement_rule: &'static str,
    candidates: Vec<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct Args {
    bars_db: PathBuf,
    report: PathBuf,
    output: PathBuf,
    rejection_report: Option<PathBuf>,
}

fn args() -> Result<Args> {
    let mut it = env::args().skip(1);
    let mut rejection_report = None;
    let mut values = BTreeMap::new();
    while let Some(flag) = it.next() {
        let key = flag
            .strip_prefix("--")
            .with_context(|| format!("invalid argument {flag}"))?
            .to_owned();
        if key == "rejection-report" {
            rejection_report = Some(
                it.next()
                    .map(PathBuf::from)
                    .context("missing --rejection-report value")?,
            );
        } else {
            values.insert(
                key,
                it.next()
                    .map(PathBuf::from)
                    .context("missing option value")?,
            );
        }
    }
    Ok(Args {
        bars_db: values.remove("bars-db").context("missing --bars-db")?,
        report: values.remove("report").context("missing --report")?,
        output: values.remove("output").context("missing --output")?,
        rejection_report,
    })
}

fn sha256(path: &PathBuf) -> Result<String> {
    Ok(format!("sha256:{:x}", Sha256::digest(std::fs::read(path)?)))
}
fn iso(ts: i64) -> Result<String> {
    Utc.timestamp_opt(ts, 0)
        .single()
        .map(|x| x.to_rfc3339())
        .context("invalid unix timestamp")
}

fn validate_bars_snapshot_path(path: &Path) -> Result<()> {
    let name = path
        .file_name()
        .and_then(|x| x.to_str())
        .unwrap_or_default()
        .to_lowercase();
    let is_sqlite_snapshot = name.ends_with(".sqlite3") || name.ends_with(".db");
    let has_forbidden_keyword = ["state", "paper", "live", "order", "execution", "fallback"]
        .iter()
        .any(|term| name.contains(term));
    if !is_sqlite_snapshot || has_forbidden_keyword {
        bail!("refusing non-bars or runtime database: {}", path.display());
    }
    Ok(())
}

fn load_bars(path: &PathBuf, symbol: &str) -> Result<Vec<Bar>> {
    validate_bars_snapshot_path(path)?;
    let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .context("open bars snapshot read-only")?;
    let mut q =
        db.prepare("SELECT ts,o,h,l,c,v FROM bars WHERE symbol=?1 AND tf='35m' ORDER BY ts")?;
    let rows = q.query_map(params![symbol], |r| {
        Ok(Bar::new(
            r.get(0)?,
            r.get(1)?,
            r.get(2)?,
            r.get(3)?,
            r.get(4)?,
            r.get(5)?,
        ))
    })?;
    let bars: Vec<_> = rows.collect::<rusqlite::Result<_>>()?;
    if bars.len() < 2 {
        bail!("bars snapshot has fewer than two BTCUSDT 35m bars");
    }
    for pair in bars.windows(2) {
        let expected_step = PRODUCTION_STRATEGY_INTERVAL_MINUTES as i64 * 60;
        if pair[1].ts - pair[0].ts != expected_step {
            bail!("35m bars are not contiguous at {}", pair[0].ts);
        }
    }
    Ok(bars)
}

fn load_funding_events(
    path: &PathBuf,
    symbol: &str,
    start_ts: i64,
    end_ts: i64,
) -> Result<Vec<tr_data::FundingEvent>> {
    validate_bars_snapshot_path(path)?;
    let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .context("open bars snapshot read-only for funding")?;
    let has_events: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='market_events')",
        [],
        |row| row.get(0),
    )?;
    if !has_events {
        return Ok(Vec::new());
    }
    let mut query = db.prepare(
        "SELECT ts, payload FROM market_events WHERE symbol=?1 AND kind='funding' AND ts>=?2 AND ts<=?3 ORDER BY ts",
    )?;
    let rows = query.query_map(params![symbol, start_ts, end_ts], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut events = Vec::new();
    for row in rows {
        let (ts, payload) = row?;
        let value: serde_json::Value = serde_json::from_str(&payload)?;
        let rate = value
            .get("rate")
            .and_then(serde_json::Value::as_f64)
            .context("funding payload lacks rate")?;
        if !rate.is_finite() {
            bail!("funding rate is not finite at {ts}");
        }
        events.push(tr_data::FundingEvent { ts, rate });
    }
    Ok(events)
}

fn select_report_window(bars: &[Bar], start_ts: i64, end_ts: i64) -> Result<Vec<Bar>> {
    let start = bars
        .iter()
        .position(|bar| bar.ts == start_ts)
        .context("report start_ts is absent from bars snapshot")?;
    let end = bars
        .iter()
        .position(|bar| bar.ts == end_ts)
        .context("report end_ts is absent from bars snapshot")?;
    if end < start {
        bail!("report window timestamps are reversed");
    }
    let selected = bars[start..=end].to_vec();
    if selected.first().map(|bar| bar.ts) != Some(start_ts)
        || selected.last().map(|bar| bar.ts) != Some(end_ts)
    {
        bail!("selected bars do not match report window timestamps");
    }
    Ok(selected)
}

fn outcome(trade: &Trade, signal_ts: i64) -> Result<Outcome> {
    let snapshot = trade
        .strategy_snapshot
        .as_ref()
        .context("trade missing strategy_snapshot")?;
    let actual = snapshot
        .signal_time
        .context("trade missing strategy_snapshot.signal_time")?;
    if actual != signal_ts {
        bail!("internal signal mapping mismatch");
    }
    Ok(Outcome {
        trade_id: format!("{}@{}", trade.entry_time, signal_ts),
        entry_time: trade.entry_time.clone(),
        entry_price: trade.entry_price,
        exit_time: trade.exit_time.clone(),
        exit_price: trade.exit_price,
        qty: trade.qty,
        gross_pnl: trade.gross_pnl,
        costs: trade.costs,
        net_pnl: trade.net_pnl,
        return_pct: trade.return_pct,
        reason: trade.reason.clone(),
    })
}

fn main() -> Result<()> {
    let a = args()?;
    let report_bytes = std::fs::read(&a.report)?;
    let report: StagedBacktestReport =
        serde_json::from_slice(&report_bytes).context("parse staged-backtest report")?;
    if report.symbol != "BTCUSDT"
        || report.interval_minutes != PRODUCTION_STRATEGY_INTERVAL_MINUTES
        || !report.completed_candles_only
        || !report.next_candle_execution
        || !report.fees_included
    {
        bail!("staged report does not satisfy completed-35m, next-candle, fee-inclusive contract");
    }
    let all_bars = load_bars(&a.bars_db, &report.symbol)?;
    let bars = select_report_window(&all_bars, report.start_ts, report.end_ts)?;
    let start = report.full_window.scored_candle_start;
    let end = report.full_window.scored_candle_end_exclusive;
    if start >= end {
        bail!("staged scoring range is empty");
    }
    // `scored_candle_end_exclusive` is an exclusive bound, so an end equal
    // to the selected window length is valid.
    if end > bars.len() {
        bail!("staged scoring range is outside the selected report window");
    }
    // A decision requires the following candle for the declared next-candle
    // execution contract. Purge the terminal candle when the report ends at
    // the end of the available window.
    let replay_end = end.min(bars.len().saturating_sub(1));
    if start >= replay_end {
        bail!("staged scoring range has no decision with a next execution candle");
    }
    let funding_events = load_funding_events(
        &a.bars_db,
        &report.symbol,
        bars[start].ts,
        bars[replay_end - 1].ts,
    )?;
    let replay = tr_strategy::run_alternative_grid_backtest_range_with_funding(
        &report.symbol,
        PRODUCTION_STRATEGY_INTERVAL_MINUTES,
        &bars,
        report.full_window.params.clone(),
        tr_strategy::DEFAULT_TESTING_BALANCE,
        tr_data::EXECUTION_ALLOCATION,
        report.slippage_bps,
        report.commission,
        start,
        replay_end,
        &funding_events,
    )
    .map_err(|error| anyhow::anyhow!("canonical offline replay failed: {error}"))?;
    let mut by_signal = BTreeMap::<i64, Vec<&Trade>>::new();
    let mut unverifiable = Vec::new();
    for trade in &replay.trades {
        match trade.strategy_snapshot.as_ref().and_then(|x| x.signal_time) {
            Some(ts) => by_signal.entry(ts).or_default().push(trade),
            None => unverifiable.push(trade.entry_time.clone()),
        }
    }
    if !unverifiable.is_empty() {
        if let Some(path) = &a.rejection_report {
            std::fs::write(
                path,
                serde_json::to_vec_pretty(
                    &serde_json::json!({"reason":"missing_signal_time","rejected_entry_times":unverifiable}),
                )?,
            )?;
        }
        bail!(
            "{} trade(s) have no persisted signal_time; no entry_time substitution was performed",
            unverifiable.len()
        );
    }
    let mut out = BufWriter::new(File::create(&a.output)?);
    let report_hash = sha256(&a.report)?;
    let refinement_path = a.output.with_file_name(format!(
        "{}.refinements.json",
        a.output
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("offline-decisions")
    ));
    let candidate_groups = [
        ("entry_search", &report.entry_search),
        ("exit_search", &report.exit_search),
        ("combination_search", &report.combination_search),
    ];
    let candidates = candidate_groups
        .into_iter()
        .flat_map(|(stage, items)| {
            items.iter().map(move |candidate| {
                serde_json::json!({
                    "stage": stage,
                    "candidate_id": candidate.candidate_id,
                    "generation_seed": candidate.generation_seed,
                    "strategy_spec_hash": candidate.strategy_spec_hash,
                "family": if candidate.stage == tr_strategy::StagedSearchStage::EntryOnly { "entry_only" }
                    else if candidate.stage == tr_strategy::StagedSearchStage::ExitOnly { "exit_only" }
                    else { "combined" },
                    "params": candidate.params,
                    "metrics": candidate.metrics,
                    "robustness_metrics": candidate.robustness_metrics,
                "drawdown_attribution": candidate.drawdown_attribution,
                    "selected": candidate.selected,
                "exit_family_count": candidate.params.exits.len(),
                "exit_families": candidate.params.exits,
                    "risk_refinement_eligible": candidate.metrics.total_return_pct.is_finite()
                        && candidate.metrics.total_return_pct > 0.0
                        && candidate.metrics.max_drawdown_pct.is_finite()
                        && (0.0..tr_strategy::MAX_FULL_WINDOW_DRAWDOWN_PCT)
                            .contains(&candidate.metrics.max_drawdown_pct),
                })
            })
        })
        .collect();
    let refinement_artifact = RefinementArtifact {
        schema_version: "bybit-trading-mlx-refinement-v1",
        source_report: a.report.display().to_string(),
        source_report_sha256: report_hash.clone(),
        symbol: report.symbol.clone(),
        interval_minutes: report.interval_minutes,
        generator_version: report.generator_version.clone(),
        strategy_spec_hash: report.strategy_spec_hash.clone(),
        generation_seed: report.generation_seed,
        risk_refinement_rule: "positive finite total_return_pct and max_drawdown_pct in [0%, 4.99%); candidates at or above the hard drawdown cap are ineligible",
        candidates,
    };
    std::fs::write(
        &refinement_path,
        serde_json::to_vec_pretty(&refinement_artifact)?,
    )?;
    let mut jepa_state = JepaState::default();
    for i in start..replay_end {
        let ts = bars[i].ts;
        let prefix = &bars[..=i];
        if !observe_completed(&mut jepa_state, prefix) {
            bail!("causal JEPA rejected completed candle {ts}");
        }
        let features =
            completed_features(prefix).context("causal JEPA has insufficient history")?;
        let jepa_forecast = forecast(&jepa_state)
            .map(serde_json::to_value)
            .transpose()?;
        let signals = by_signal.get(&ts).cloned().unwrap_or_default();
        let (action, direction, stop, target, params, outcomes) = match signals.as_slice() {
            [] => ("HOLD", "LONG", 0.0, 0.0, serde_json::json!({}), Vec::new()),
            [first, rest @ ..] => {
                let s = first
                    .strategy_snapshot
                    .as_ref()
                    .context("missing trade snapshot")?;
                let d = match s.params.direction {
                    TradeDirection::Long => "LONG",
                    TradeDirection::Short => "SHORT",
                };
                let first_params = serde_json::to_value(&s.params)?;
                for trade in rest {
                    let grouped = trade
                        .strategy_snapshot
                        .as_ref()
                        .context("missing trade snapshot")?;
                    let grouped_direction = match grouped.params.direction {
                        TradeDirection::Long => "LONG",
                        TradeDirection::Short => "SHORT",
                    };
                    if grouped_direction != d
                        || serde_json::to_value(&grouped.params)? != first_params
                        || grouped.stop_cap_pct != s.stop_cap_pct
                        || grouped.target_cap_pct != s.target_cap_pct
                    {
                        bail!("inconsistent strategy mapping for signal_time {ts}");
                    }
                }
                let outcomes = signals
                    .iter()
                    .map(|trade| outcome(trade, ts))
                    .collect::<Result<Vec<_>>>()?;
                (
                    d,
                    d,
                    s.stop_cap_pct,
                    s.target_cap_pct,
                    first_params,
                    outcomes,
                )
            }
        };
        let next_ts = bars[i + 1].ts;
        let label_horizon_end_ts = outcomes
            .iter()
            .filter_map(|x| x.exit_time.parse::<i64>().ok())
            .max()
            .unwrap_or(next_ts);
        let row = Decision {
            schema_version: "bybit-trading-mlx-decision-v1",
            episode_id: format!("BTCUSDT-35m-{ts}"),
            symbol: report.symbol.clone(),
            venue: "BYBIT",
            timeframe: "35m",
            decision_ts: ts,
            decision_at: iso(ts)?,
            observation_start_ts: bars[0].ts,
            observation_end_ts: ts,
            label_horizon_end_ts,
            jepa: JepaRef {
                feature_set_id: "jepa-deterministic-v3",
                event_at: iso(ts)?,
                available_at: iso(ts)?,
                causal: true,
                values: features.values,
                regime: format!("{:?}", features.regime),
                forecast: jepa_forecast.unwrap_or(serde_json::Value::Null),
            },
            strategy: StrategyRef {
                candidate_id: report.full_window.candidate_id.clone(),
                entry_signal: !outcomes.is_empty(),
                direction,
                params,
            },
            label: Label {
                action,
                size_pct: if outcomes.is_empty() { 0.0 } else { 100.0 },
                stop_loss_pct: stop,
                take_profit_pct: target,
                rationale: if outcomes.is_empty() {
                    "No executable strategy entry signal at the completed decision candle.".into()
                } else {
                    "Action emitted by the canonical causal BYBIT offline replay at the completed decision candle."
                        .into()
                },
                label_method: "bybit_full_window_causal_replay",
                label_horizon: "next_candle_entry_until_exit",
            },
            outcomes,
            provenance: Provenance {
                source_report: a.report.display().to_string(),
                source_report_sha256: report_hash.clone(),
                candle_data_hash: report.candle_data_hash.clone(),
                generator_version: report.generator_version.clone(),
                strategy_spec_hash: report.strategy_spec_hash.clone(),
                full_window_candidate_id: report.full_window.candidate_id.clone(),
                completed_candles_only: report.completed_candles_only,
                next_candle_execution: report.next_candle_execution,
                fees_included: report.fees_included,
                shared_order_engine: report.shared_order_engine,
            },
        };
        serde_json::to_writer(&mut out, &row)?;
        out.write_all(b"\n")?;
    }
    out.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_report_window_when_database_has_extra_history() {
        let step = (PRODUCTION_STRATEGY_INTERVAL_MINUTES * 60) as i64;
        let bars = (0..8)
            .map(|index| Bar::new(index * step, 1.0, 1.0, 1.0, 1.0, 1.0))
            .collect::<Vec<_>>();
        let selected =
            select_report_window(&bars, step, 5 * step).expect("window should be selected");
        assert_eq!(selected.first().unwrap().ts, step);
        assert_eq!(selected.last().unwrap().ts, 5 * step);
        assert_eq!(selected.len(), 5);
    }

    #[test]
    fn rejects_legacy_four_minute_spacing_in_bars_snapshot() {
        let dir =
            std::env::temp_dir().join(format!("offline-export-interval-{}", std::process::id()));
        let path = dir.join("bars.sqlite3");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = Connection::open(&path).unwrap();
        db.execute("CREATE TABLE bars(symbol TEXT, tf TEXT, ts INTEGER, o REAL, h REAL, l REAL, c REAL, v REAL)", [])
            .unwrap();
        for index in 0..3_i64 {
            db.execute(
                "INSERT INTO bars VALUES ('BTCUSDT','35m',?1,1,1,1,1,1)",
                [index * 240],
            )
            .unwrap();
        }
        drop(db);
        assert!(load_bars(&path, "BTCUSDT").is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn funding_is_loaded_only_from_the_supplied_snapshot() {
        let dir =
            std::env::temp_dir().join(format!("offline-export-funding-{}", std::process::id()));
        let path = dir.join("bars.sqlite3");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = Connection::open(&path).unwrap();
        db.execute_batch(
            "CREATE TABLE market_events(symbol TEXT, kind TEXT, ts INTEGER, payload TEXT);
             INSERT INTO market_events VALUES ('BTCUSDT','funding',120,'{\"rate\":0.0001}');",
        )
        .unwrap();
        drop(db);
        let events = load_funding_events(&path, "BTCUSDT", 0, 240).unwrap();
        assert_eq!(
            events,
            vec![tr_data::FundingEvent {
                ts: 120,
                rate: 0.0001
            }]
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn missing_signal_time_is_not_reconstructed() {
        let trade = Trade {
            entry_time: "20".into(),
            exit_time: "30".into(),
            entry_price: 1.0,
            exit_price: 1.0,
            qty: 1.0,
            gross_pnl: 0.0,
            costs: 0.0,
            net_pnl: 0.0,
            return_pct: 0.0,
            reason: "x".into(),
            strategy_snapshot: None,
        };
        assert!(outcome(&trade, 10).is_err());
    }
}
