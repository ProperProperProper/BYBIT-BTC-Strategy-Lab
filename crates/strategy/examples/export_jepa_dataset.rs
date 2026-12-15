//! Read-only exporter for the canonical causal JEPA state.
//!
//! This exporter intentionally reads only a copied SQLite market-data snapshot
//! and emits JSONL for the separate trading-mlx offline dataset pipeline. It
//! never opens paper/live state and never calls an order or execution path.

use std::{
    collections::HashMap,
    env,
    fs::File,
    io::{BufWriter, Write},
    path::PathBuf,
};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OpenFlags, params};
use serde::Serialize;
use tr_core::Bar;

use tr_strategy::{JepaState, completed_features, forecast, observe_completed};

#[derive(Debug)]
struct Args {
    bars_db: PathBuf,
    output: PathBuf,
    symbol: String,
    timeframe: String,
    limit: usize,
}

#[derive(Serialize)]
struct ExportRow<'a> {
    schema_version: &'static str,
    episode_id: String,
    symbol: &'a str,
    venue: &'static str,
    timeframe: &'a str,
    decision_ts: i64,
    event_ts: i64,
    available_ts: i64,
    feature_set_id: &'static str,
    encoder_id: &'static str,
    encoder_revision: &'static str,
    latent_vector: [f64; 11],
    regime: tr_strategy::JepaRegime,
    forecast: Option<tr_strategy::JepaForecast>,
}

fn usage() -> ! {
    eprintln!(
        "usage: export_jepa_dataset --bars-db SNAPSHOT.sqlite3 --output features.jsonl [--symbol BTCUSDT] [--timeframe 35m] [--limit N]"
    );
    std::process::exit(2);
}

fn parse_args() -> Args {
    let mut values = HashMap::new();
    let mut iter = env::args().skip(1);
    while let Some(flag) = iter.next() {
        let Some(value) = iter.next() else { usage() };
        values.insert(flag, value);
    }
    let bars_db = values
        .get("--bars-db")
        .map(PathBuf::from)
        .unwrap_or_else(|| usage());
    let output = values
        .get("--output")
        .map(PathBuf::from)
        .unwrap_or_else(|| usage());
    let symbol = values
        .get("--symbol")
        .cloned()
        .unwrap_or_else(|| "BTCUSDT".into());
    let timeframe = values
        .get("--timeframe")
        .cloned()
        .unwrap_or_else(|| "35m".into());
    let limit = values
        .get("--limit")
        .map(|v| v.parse().unwrap_or_else(|_| usage()))
        .unwrap_or(0);
    if symbol != "BTCUSDT" || timeframe != "35m" {
        usage()
    }
    Args {
        bars_db,
        output,
        symbol,
        timeframe,
        limit,
    }
}

fn load_bars(args: &Args) -> Result<Vec<Bar>> {
    let connection = Connection::open_with_flags(&args.bars_db, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| {
        format!("opening read-only bars database {}", args.bars_db.display())
    })?;
    let limit = if args.limit == 0 {
        i64::MAX
    } else {
        args.limit as i64
    };
    let mut query = connection.prepare(
        "SELECT ts, o, h, l, c, v FROM bars WHERE symbol=?1 AND tf=?2 ORDER BY ts ASC LIMIT ?3",
    )?;
    let rows = query.query_map(params![&args.symbol, &args.timeframe, limit], |row| {
        Ok(Bar::new(
            row.get(0)?,
            row.get(1)?,
            row.get(2)?,
            row.get(3)?,
            row.get(4)?,
            row.get(5)?,
        ))
    })?;
    let bars = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    if bars.len() < 2 {
        bail!("need at least two completed 35m bars; found {}", bars.len())
    }
    Ok(bars)
}

fn main() -> Result<()> {
    let args = parse_args();
    let bars = load_bars(&args)?;
    if let Some(parent) = args.output.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let mut writer = BufWriter::new(File::create(&args.output)?);
    let mut state = JepaState::default();
    let encoder_revision = option_env!("TRADING_MLX_JEPA_REVISION").unwrap_or("source-jepa.rs");
    let mut exported = 0usize;
    for index in 1..bars.len() {
        let prefix = &bars[..=index];
        if !observe_completed(&mut state, prefix) {
            continue;
        }
        let Some(features) = completed_features(prefix) else {
            continue;
        };
        let row = ExportRow {
            schema_version: "bybit-jepa-v1",
            episode_id: format!("{}-35m-{}", args.symbol, bars[index].ts),
            symbol: &args.symbol,
            venue: "BYBIT",
            timeframe: &args.timeframe,
            decision_ts: bars[index].ts,
            event_ts: bars[index].ts,
            available_ts: bars[index].ts,
            feature_set_id: "jepa-deterministic-v3",
            encoder_id: "crates/strategy/src/jepa.rs",
            encoder_revision,
            latent_vector: features.values,
            regime: features.regime,
            forecast: forecast(&state),
        };
        serde_json::to_writer(&mut writer, &row)?;
        writer.write_all(b"\n")?;
        exported += 1;
    }
    writer.flush()?;
    eprintln!(
        "exported {} causal JEPA rows to {}",
        exported,
        args.output.display()
    );
    Ok(())
}
