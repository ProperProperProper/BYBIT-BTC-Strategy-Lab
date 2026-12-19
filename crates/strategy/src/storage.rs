use crate::agents::EquationRewrite;
use crate::model::{
    BacktestResult, DEFAULT_TESTING_BALANCE, StrategyParams, SymbolPaperConfig, TradingSystemConfig,
};
use crate::optimizer::{STRATEGY_INTERVALS, is_promotion_eligible};
use crate::parity::{ReplayManifest, ResultLedger, ResultLedgerKind};
use anyhow::{Context, Result};
use rusqlite::{OptionalExtension, params};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ResearchTaskStatus {
    Queued,
    Running,
    Completed,
    Failed,
    Rejected,
    Promoted,
}
impl ResearchTaskStatus {
    fn text(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Rejected => "rejected",
            Self::Promoted => "promoted",
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ResearchTask {
    pub id: String,
    pub hypothesis_type: String,
    pub params_json: String,
    pub config_json: String,
    pub source_start_ts: i64,
    pub source_end_ts: i64,
    pub source_candle_hash: String,
    pub status: ResearchTaskStatus,
    pub created_at: i64,
    pub updated_at: i64,
    pub claimed_at: Option<i64>,
    pub attempt_count: u32,
    pub error: Option<String>,
    pub result_manifest_ref: Option<String>,
}
#[derive(Debug, Clone)]
pub struct NewResearchTask {
    pub id: String,
    pub hypothesis_type: String,
    pub params_json: String,
    pub config_json: String,
    pub source_start_ts: i64,
    pub source_end_ts: i64,
    pub source_candle_hash: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BacktestStatsRecord {
    pub interval: usize,
    pub return_pct: f64,
    pub win_rate: f64,
    pub profit_factor: f64,
    pub total_trades: usize,
    pub cum_pnl_usd: f64,
    #[serde(default)]
    pub campaign_count: usize,
    #[serde(default)]
    pub fill_count: usize,
    #[serde(default)]
    pub build_hash: String,
    #[serde(default)]
    pub config_hash: String,
    #[serde(default)]
    pub recorded_at: i64,
}

fn result_metadata(res: &BacktestResult) -> (String, String) {
    // Package versions are not source provenance; unknown builds must remain
    // visibly unproven rather than masquerading as a current deployment.
    let build_hash = option_env!("GIT_COMMIT_HASH")
        .unwrap_or("unknown")
        .to_string();
    let config_hash = candidate_fingerprint(&res.symbol, res.interval, &res.params);
    (build_hash, config_hash)
}

/// Stable identity of the exact candidate consumed by research and execution.
/// This deliberately uses an explicit versioned record and SHA-256 rather than
/// Rust's `DefaultHasher`, whose output is not a durable cross-process contract.
pub fn candidate_fingerprint(symbol: &str, interval: usize, params: &StrategyParams) -> String {
    use sha2::{Digest, Sha256};
    #[derive(serde::Serialize)]
    struct Candidate<'a> {
        schema_version: u32,
        symbol: &'a str,
        interval: usize,
        params: &'a StrategyParams,
    }
    let bytes = serde_json::to_vec(&Candidate {
        schema_version: 1,
        symbol,
        interval,
        params,
    })
    .expect("candidate identity must serialize");
    format!("{:x}", Sha256::digest(bytes))
}

/// A profitable parameter set retained for warm-starting future optimization runs.
#[derive(Debug, Clone)]
pub struct ProfitableParamSeed {
    pub interval: usize,
    pub params: StrategyParams,
    pub return_pct: f64,
    pub total_trades: usize,
}

/// Persistent read-only Bybit execution used by the live-fill chart.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct LiveExecutionFill {
    pub exec_id: String,
    pub order_id: String,
    pub ts_ms: i64,
    pub side: String,
    pub price: f64,
    pub qty: f64,
    pub fee: f64,
    pub is_maker: bool,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct LivePositionRisk {
    pub side: String,
    pub size: f64,
    pub entry_price: f64,
    pub stop_loss: f64,
    pub take_profit: f64,
    #[serde(default)]
    pub mark_price: Option<f64>,
    #[serde(default)]
    pub margin_ratio: Option<f64>,
    #[serde(default)]
    pub unrealized_pnl: Option<f64>,
    #[serde(default)]
    pub liquidation_distance: Option<f64>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct LiveRecoverySnapshot {
    pub generation: i64,
    pub cursor_ms: i64,
    pub fills: Vec<LiveExecutionFill>,
    pub risk: Option<LivePositionRisk>,
}

pub fn save_live_position_risk(root: &Path, risk: Option<&LivePositionRisk>) -> Result<()> {
    std::fs::create_dir_all(root)?;
    let path = root.join("live_position_risk.json");
    if let Some(risk) = risk {
        let tmp = root.join(format!(
            ".live_position_risk.json.{}.tmp",
            std::process::id()
        ));
        let bytes = serde_json::to_vec_pretty(risk)?;
        {
            use std::io::Write;
            let mut file = std::fs::File::create(&tmp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
        }
        std::fs::rename(&tmp, &path)?;
    } else if path.exists() {
        let cleared = root.join("live_position_risk.cleared");
        let _ = std::fs::remove_file(&cleared);
        std::fs::rename(path, cleared)?;
    }
    Ok(())
}

pub fn load_live_position_risk(root: &Path) -> Option<LivePositionRisk> {
    serde_json::from_slice(&std::fs::read(root.join("live_position_risk.json")).ok()?).ok()
}

fn validate_live_fill(fill: &LiveExecutionFill) -> Result<()> {
    anyhow::ensure!(
        !fill.exec_id.trim().is_empty() && !fill.order_id.trim().is_empty(),
        "fill IDs must not be empty"
    );
    anyhow::ensure!(
        fill.ts_ms >= 0
            && fill.price.is_finite()
            && fill.price > 0.0
            && fill.qty.is_finite()
            && fill.qty > 0.0
            && fill.fee.is_finite()
            && fill.fee >= 0.0,
        "invalid fill {}",
        fill.exec_id
    );
    anyhow::ensure!(
        matches!(
            fill.side.trim().to_ascii_uppercase().as_str(),
            "BUY" | "SELL"
        ),
        "invalid fill side for {}",
        fill.exec_id
    );
    Ok(())
}

pub fn save_live_recovery_snapshot(
    root: &Path,
    fills: &[LiveExecutionFill],
    risk: Option<&LivePositionRisk>,
    cursor_ms: i64,
) -> Result<LiveRecoverySnapshot> {
    anyhow::ensure!(cursor_ms >= 0, "recovery cursor must be non-negative");
    let mut conn = open_param_db(root)?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    for fill in fills {
        validate_live_fill(fill)?;
        let existing: Option<LiveExecutionFill> = tx
            .query_row(
                "SELECT exec_id,order_id,ts_ms,side,price,qty,fee,is_maker FROM live_execution_fills WHERE exec_id=?1",
                [&fill.exec_id],
                |row| {
                    Ok(LiveExecutionFill {
                        exec_id: row.get(0)?,
                        order_id: row.get(1)?,
                        ts_ms: row.get(2)?,
                        side: row.get(3)?,
                        price: row.get(4)?,
                        qty: row.get(5)?,
                        fee: row.get(6)?,
                        is_maker: row.get::<_, i64>(7)? != 0,
                    })
                },
            )
            .optional()?;
        if let Some(previous) = existing {
            anyhow::ensure!(
                previous == *fill,
                "execution {} changed after persistence",
                fill.exec_id
            );
        } else {
            tx.execute("INSERT INTO live_execution_fills(exec_id,order_id,ts_ms,side,price,qty,fee,is_maker,stored_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,unixepoch())", params![fill.exec_id, fill.order_id, fill.ts_ms, fill.side, fill.price, fill.qty, fill.fee, fill.is_maker as i64])?;
        }
    }
    let previous: Option<(i64, i64)> = tx
        .query_row(
            "SELECT generation,cursor_ms FROM live_recovery_snapshot WHERE id=1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if let Some((_, previous_cursor)) = previous {
        anyhow::ensure!(
            cursor_ms >= previous_cursor,
            "recovery cursor moved backwards from {previous_cursor} to {cursor_ms}"
        );
    }
    let generation = previous.map_or(1, |(generation, _)| generation + 1);
    let risk_json = risk.map(serde_json::to_string).transpose()?;
    tx.execute("INSERT INTO live_recovery_snapshot(id,generation,cursor_ms,risk_json) VALUES (1,?1,?2,?3) ON CONFLICT(id) DO UPDATE SET generation=excluded.generation,cursor_ms=excluded.cursor_ms,risk_json=excluded.risk_json", params![generation, cursor_ms, risk_json])?;
    tx.commit()?;
    load_live_recovery_snapshot(root, cursor_ms)?
        .ok_or_else(|| anyhow::anyhow!("published recovery generation disappeared"))
}

pub fn load_live_recovery_snapshot(
    root: &Path,
    anchor_ms: i64,
) -> Result<Option<LiveRecoverySnapshot>> {
    let conn = open_param_db(root)?;
    let row: Option<(i64, i64, Option<String>)> = conn
        .query_row(
            "SELECT generation,cursor_ms,risk_json FROM live_recovery_snapshot WHERE id=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((generation, cursor_ms, risk_json)) = row else {
        return Ok(None);
    };
    anyhow::ensure!(
        generation > 0 && cursor_ms >= 0 && cursor_ms <= anchor_ms,
        "invalid or mismatched recovery snapshot"
    );
    Ok(Some(LiveRecoverySnapshot {
        generation,
        cursor_ms,
        risk: risk_json.map(|j| serde_json::from_str(&j)).transpose()?,
        // A generation is a self-contained view. Do not let a later fill that
        // was inserted by another recovery pass leak into an older snapshot.
        fills: load_live_execution_fills(root, cursor_ms)?,
    }))
}

static INITIALIZED_PARAM_DBS: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();

fn open_param_db(root: &Path) -> Result<rusqlite::Connection> {
    let path = root.join("bars.sqlite3");
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut conn = rusqlite::Connection::open(&path)?;
    conn.busy_timeout(std::time::Duration::from_secs(15))?;
    conn.pragma_update(None, "synchronous", "FULL")?;
    conn.pragma_update(None, "foreign_keys", true)?;

    let cache = INITIALIZED_PARAM_DBS.get_or_init(|| Mutex::new(HashSet::new()));
    let already_initialized = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .contains(&path);
    if !already_initialized {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS profitable_strategy_params (
                symbol TEXT NOT NULL, interval INTEGER NOT NULL, params_json TEXT NOT NULL,
                return_pct REAL NOT NULL, total_trades INTEGER NOT NULL, updated_at INTEGER NOT NULL,
                PRIMARY KEY(symbol, interval, params_json)
            );
            CREATE TABLE IF NOT EXISTS best_interval_evidence (
                symbol TEXT PRIMARY KEY, interval INTEGER NOT NULL, return_pct REAL NOT NULL,
                win_rate REAL NOT NULL, profit_factor REAL NOT NULL, total_trades INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS research_runs (
                run_id TEXT PRIMARY KEY, symbol TEXT NOT NULL, interval INTEGER NOT NULL,
                scored_start_ts INTEGER, scored_end_ts INTEGER, input_rows INTEGER NOT NULL,
                scored_rows INTEGER NOT NULL, expected_scored_rows INTEGER NOT NULL,
                data_hash TEXT NOT NULL, manifest_json TEXT NOT NULL, created_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS interval_evidence (
                symbol TEXT NOT NULL, interval INTEGER NOT NULL, return_pct REAL NOT NULL,
                win_rate REAL NOT NULL, profit_factor REAL NOT NULL, total_trades INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                PRIMARY KEY(symbol, interval)
            );
            CREATE TABLE IF NOT EXISTS staged_promotion_evidence (
                digest TEXT PRIMARY KEY, evidence BLOB NOT NULL
            );
            CREATE TABLE IF NOT EXISTS winning_strategies (
                id INTEGER PRIMARY KEY AUTOINCREMENT, symbol TEXT NOT NULL, interval INTEGER NOT NULL,
                direction TEXT NOT NULL, rank INTEGER NOT NULL, source TEXT NOT NULL,
                params_json TEXT NOT NULL, result_json TEXT NOT NULL, created_at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS winning_strategies_batch
                ON winning_strategies(symbol, source, interval, rank, created_at, id);
            CREATE TABLE IF NOT EXISTS equation_winning_strategies (
                id INTEGER PRIMARY KEY AUTOINCREMENT, symbol TEXT NOT NULL, interval INTEGER NOT NULL,
                strategy_id TEXT NOT NULL, rank INTEGER NOT NULL, source TEXT NOT NULL,
                rewrite_json TEXT NOT NULL, result_json TEXT NOT NULL, evidence_json TEXT NOT NULL,
                created_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS optimizer_direction_runs (
                id INTEGER PRIMARY KEY AUTOINCREMENT, symbol TEXT NOT NULL, interval INTEGER NOT NULL,
                direction TEXT NOT NULL, candidate_count INTEGER NOT NULL, completed_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS live_execution_fills (
                exec_id TEXT PRIMARY KEY, order_id TEXT NOT NULL, ts_ms INTEGER NOT NULL,
                side TEXT NOT NULL, price REAL NOT NULL, qty REAL NOT NULL,
                fee REAL NOT NULL, is_maker INTEGER NOT NULL, stored_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS live_recovery_snapshot (
                id INTEGER PRIMARY KEY CHECK (id = 1), generation INTEGER NOT NULL,
                cursor_ms INTEGER NOT NULL, risk_json TEXT
            );
            CREATE TABLE IF NOT EXISTS research_tasks (
                id TEXT PRIMARY KEY, hypothesis_type TEXT NOT NULL, params_json TEXT NOT NULL,
                config_json TEXT NOT NULL, source_start_ts INTEGER NOT NULL, source_end_ts INTEGER NOT NULL,
                source_candle_hash TEXT NOT NULL, status TEXT NOT NULL, created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL, claimed_at INTEGER, attempt_count INTEGER NOT NULL DEFAULT 0,
                error TEXT, result_manifest_ref TEXT
            );",
        )?;
        // The production contract is a single F35-minute interval.  Older
        // workers wrote 5/7-minute rows into these tables; remove them whenever
        // the database is opened so stale evidence cannot influence selection or
        // dashboard reads.
        conn.execute("DELETE FROM interval_evidence WHERE interval != 35", [])?;
        conn.execute(
            "DELETE FROM best_interval_evidence WHERE interval != 35",
            [],
        )?;
        conn.execute(
            "DELETE FROM profitable_strategy_params WHERE interval != 35",
            [],
        )?;
        conn.execute("DELETE FROM winning_strategies WHERE interval != 35", [])?;
        conn.execute(
            "DELETE FROM equation_winning_strategies WHERE interval != 35",
            [],
        )?;
        conn.execute(
            "DELETE FROM optimizer_direction_runs WHERE interval != 35",
            [],
        )?;
        migrate_strategy_catalogue(&mut conn)?;
        cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(path);
    }
    Ok(conn)
}

/// A structural hypothesis and its four independent parameter namespaces.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CatalogueStrategy {
    pub entry_id: String,
    pub entry_definition: String,
    pub exit_id: String,
    pub exit_definition: String,
    pub entry_params: serde_json::Value,
    pub exit_params: serde_json::Value,
    pub filter_params: serde_json::Value,
    pub risk_params: serde_json::Value,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CatalogueRecord {
    pub strategy_id: String,
    pub canonical_id: String,
    pub strategy: CatalogueStrategy,
}

const STRATEGY_KB: &str = include_str!("../../../TRADING_STRATEGY_KB.md");

fn catalogue_number(id: &str, prefix: char, width: usize) -> Result<i64> {
    let number: i64 = id
        .strip_prefix(prefix)
        .context("invalid catalogue ID prefix")?
        .parse()?;
    anyhow::ensure!(
        number > 0 && id == format!("{prefix}{number:0width$}"),
        "invalid catalogue ID {id}"
    );
    Ok(number)
}

fn catalogue_fingerprint(strategy: &CatalogueStrategy) -> Result<String> {
    let mut namespaces = serde_json::json!([strategy.entry_id, strategy.exit_id]);
    let fields = namespaces.as_array_mut().unwrap();
    for value in [
        &strategy.entry_params,
        &strategy.exit_params,
        &strategy.filter_params,
        &strategy.risk_params,
    ] {
        anyhow::ensure!(
            value.is_object(),
            "catalogue parameters must be JSON objects"
        );
        let mut canonical = value.clone();
        canonical.sort_all_objects();
        fields.push(canonical);
    }
    Ok(serde_json::to_string(&namespaces)?)
}

fn insert_catalogue_strategy(
    conn: &rusqlite::Transaction<'_>,
    strategy: &CatalogueStrategy,
    imported_id: Option<i64>,
) -> Result<i64> {
    let fingerprint = catalogue_fingerprint(strategy)?;
    for (prefix, id, definition) in [
        ('E', &strategy.entry_id, &strategy.entry_definition),
        ('X', &strategy.exit_id, &strategy.exit_definition),
    ] {
        catalogue_number(id, prefix, 2)?;
        let definition = definition.trim();
        anyhow::ensure!(!definition.is_empty(), "empty definition for {id}");
        conn.execute(
            "INSERT INTO catalogue_modules(id,definition) VALUES (?1,?2) ON CONFLICT(id) DO NOTHING",
            params![id, definition],
        )?;
        let identical: bool = conn.query_row(
            "SELECT definition=?2 FROM catalogue_modules WHERE id=?1",
            params![id, definition],
            |r| r.get(0),
        )?;
        anyhow::ensure!(identical, "conflicting catalogue definition for {id}");
    }
    let existing: Option<i64> = conn
        .query_row(
            "SELECT id FROM strategy_catalogue WHERE fingerprint=?1",
            [&fingerprint],
            |r| r.get(0),
        )
        .optional()?;
    let id = match (existing, imported_id) {
        (Some(id), None) => return Ok(id),
        (_, Some(id)) => id,
        (None, None) => {
            conn.query_row("SELECT COALESCE(MAX(id),0)+1 FROM catalogue_ids", [], |r| {
                r.get(0)
            })?
        }
    };
    let canonical = existing.unwrap_or(id);
    if existing.is_none() {
        conn.execute("INSERT INTO strategy_catalogue(id,entry_id,exit_id,entry_params,exit_params,filter_params,risk_params,fingerprint)
            VALUES (?1,?2,?3,?4,?5,?6,?7,?8)", params![id,strategy.entry_id,strategy.exit_id,
            strategy.entry_params.to_string(),strategy.exit_params.to_string(),strategy.filter_params.to_string(),
            strategy.risk_params.to_string(),fingerprint])?;
    }
    conn.execute(
        "INSERT INTO catalogue_ids(id,canonical_id) VALUES (?1,?2)",
        params![id, canonical],
    )?;
    Ok(canonical)
}

fn migrate_strategy_catalogue(conn: &mut rusqlite::Connection) -> Result<()> {
    // Creating this table and importing every row share one transaction. Its
    // existence therefore also marks completion of this migration.
    let migrated = |conn: &rusqlite::Connection| -> rusqlite::Result<bool> {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='catalogue_ids')",
            [],
            |r| r.get(0),
        )
    };
    if migrated(conn)? {
        return Ok(());
    }
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if migrated(&tx)? {
        return Ok(());
    }
    tx.execute_batch("CREATE TABLE catalogue_modules(id TEXT PRIMARY KEY NOT NULL, definition TEXT NOT NULL);
        CREATE TABLE strategy_catalogue(id INTEGER PRIMARY KEY, entry_id TEXT NOT NULL REFERENCES catalogue_modules(id),
            exit_id TEXT NOT NULL REFERENCES catalogue_modules(id), entry_params TEXT NOT NULL, exit_params TEXT NOT NULL,
            filter_params TEXT NOT NULL, risk_params TEXT NOT NULL, fingerprint TEXT NOT NULL UNIQUE);
        CREATE TABLE catalogue_ids(id INTEGER PRIMARY KEY, canonical_id INTEGER NOT NULL REFERENCES strategy_catalogue(id));")?;
    let mut definitions = HashMap::new();
    let mut pairs = std::collections::BTreeMap::new();
    let mut lines = STRATEGY_KB.lines().peekable();
    while let Some(line) = lines.next() {
        if line.starts_with("| E") || line.starts_with("| S") {
            let cells: Vec<_> = line.trim_matches('|').split('|').map(str::trim).collect();
            if catalogue_number(cells[0], 'E', 2).is_ok() {
                anyhow::ensure!(
                    cells.len() == 2 && definitions.insert(cells[0], cells[1].to_owned()).is_none(),
                    "invalid entry definition: {line}"
                );
            } else if catalogue_number(cells[0], 'S', 3).is_ok() {
                anyhow::ensure!(cells.len() % 3 == 0, "incomplete catalogue row: {line}");
                for group in cells.as_chunks::<3>().0 {
                    let id = catalogue_number(group[0], 'S', 3)?;
                    anyhow::ensure!(
                        pairs.insert(id, (group[1], group[2])).is_none(),
                        "duplicate strategy ID {}",
                        group[0]
                    );
                }
            }
        } else if let Some((id, title)) = line.split_once(' ')
            && catalogue_number(id, 'X', 2).is_ok()
        {
            let mut definition = vec![title];
            while let Some(body) = lines.next_if(|l| l.starts_with("    ")) {
                definition.push(body.trim());
            }
            anyhow::ensure!(
                definition.len() > 1 && definitions.insert(id, definition.join("\n")).is_none(),
                "invalid exit definition for {id}"
            );
        }
    }
    anyhow::ensure!(
        pairs.keys().copied().eq(1..=200),
        "expected KB strategy IDs S001 through S200"
    );
    for (id, (entry, exit)) in pairs {
        let empty = || serde_json::json!({});
        let strategy = CatalogueStrategy {
            entry_id: entry.into(),
            exit_id: exit.into(),
            entry_definition: definitions
                .get(entry)
                .with_context(|| format!("missing {entry}"))?
                .clone(),
            exit_definition: definitions
                .get(exit)
                .with_context(|| format!("missing {exit}"))?
                .clone(),
            entry_params: empty(),
            exit_params: empty(),
            filter_params: empty(),
            risk_params: empty(),
        };
        insert_catalogue_strategy(&tx, &strategy, Some(id))?;
    }
    tx.commit()?;
    Ok(())
}

/// Append a research hypothesis, returning its canonical S-number on insert or retry.
pub fn append_catalogue_strategy(root: &Path, strategy: &CatalogueStrategy) -> Result<String> {
    let mut conn = open_param_db(root)?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let id = insert_catalogue_strategy(&tx, strategy, None)?;
    tx.commit()?;
    Ok(format!("S{id:03}"))
}

/// Read all public IDs, including historical aliases, in numeric order.
pub fn load_strategy_catalogue(root: &Path) -> Result<Vec<CatalogueRecord>> {
    let conn = open_param_db(root)?;
    let mut stmt = conn.prepare(
        "SELECT a.id,s.id,e.id,e.definition,x.id,x.definition,
        s.entry_params,s.exit_params,s.filter_params,s.risk_params FROM catalogue_ids a
        JOIN strategy_catalogue s ON s.id=a.canonical_id JOIN catalogue_modules e ON e.id=s.entry_id
        JOIN catalogue_modules x ON x.id=s.exit_id ORDER BY a.id",
    )?;
    let mut rows = stmt.query([])?;
    let mut records = Vec::new();
    while let Some(row) = rows.next()? {
        let json = |index| -> Result<serde_json::Value> {
            Ok(serde_json::from_str(row.get_ref(index)?.as_str()?)?)
        };
        records.push(CatalogueRecord {
            strategy_id: format!("S{:03}", row.get::<_, i64>(0)?),
            canonical_id: format!("S{:03}", row.get::<_, i64>(1)?),
            strategy: CatalogueStrategy {
                entry_id: row.get(2)?,
                entry_definition: row.get(3)?,
                exit_id: row.get(4)?,
                exit_definition: row.get(5)?,
                entry_params: json(6)?,
                exit_params: json(7)?,
                filter_params: json(8)?,
                risk_params: json(9)?,
            },
        });
    }
    Ok(records)
}

pub fn enqueue_research_task(root: &Path, t: &NewResearchTask, now: i64) -> Result<bool> {
    let c = open_param_db(root)?;
    Ok(c.execute("INSERT OR IGNORE INTO research_tasks(id,hypothesis_type,params_json,config_json,source_start_ts,source_end_ts,source_candle_hash,status,created_at,updated_at)VALUES(?1,?2,?3,?4,?5,?6,?7,'queued',?8,?8)",params![t.id,t.hypothesis_type,t.params_json,t.config_json,t.source_start_ts,t.source_end_ts,t.source_candle_hash,now])?==1)
}
pub fn claim_research_task(
    root: &Path,
    _worker: &str,
    lease: Duration,
) -> Result<Option<ResearchTask>> {
    let now = chrono::Utc::now().timestamp();
    let mut c = open_param_db(root)?;
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    tx.execute(
        "UPDATE research_tasks SET status='queued',claimed_at=NULL WHERE status='running' AND updated_at<=?1",
        params![now - lease.as_secs() as i64],
    )?;
    let id: Option<String> = tx
        .query_row(
            "SELECT id FROM research_tasks WHERE status='queued' ORDER BY created_at,id LIMIT 1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    let Some(id) = id else {
        tx.commit()?;
        return Ok(None);
    };
    tx.execute("UPDATE research_tasks SET status='running',updated_at=?1,claimed_at=?1,attempt_count=attempt_count+1,error=NULL WHERE id=?2",params![now,id])?;
    let t=tx.query_row("SELECT id,hypothesis_type,params_json,config_json,source_start_ts,source_end_ts,source_candle_hash,status,created_at,updated_at,claimed_at,attempt_count,error,result_manifest_ref FROM research_tasks WHERE id=?1",params![id],|r|Ok(ResearchTask{id:r.get(0)?,hypothesis_type:r.get(1)?,params_json:r.get(2)?,config_json:r.get(3)?,source_start_ts:r.get(4)?,source_end_ts:r.get(5)?,source_candle_hash:r.get(6)?,status:match r.get::<_,String>(7)?.as_str(){"queued"=>ResearchTaskStatus::Queued,"running"=>ResearchTaskStatus::Running,"completed"=>ResearchTaskStatus::Completed,"failed"=>ResearchTaskStatus::Failed,"rejected"=>ResearchTaskStatus::Rejected,"promoted"=>ResearchTaskStatus::Promoted,_=>ResearchTaskStatus::Failed},created_at:r.get(8)?,updated_at:r.get(9)?,claimed_at:r.get(10)?,attempt_count:r.get::<_,i64>(11)?as u32,error:r.get(12)?,result_manifest_ref:r.get(13)?}))?;
    tx.commit()?;
    Ok(Some(t))
}
pub fn finish_research_task(
    root: &Path,
    id: &str,
    status: ResearchTaskStatus,
    error: Option<&str>,
    manifest: Option<&str>,
) -> Result<bool> {
    let c = open_param_db(root)?;
    Ok(c.execute("UPDATE research_tasks SET status=?1,updated_at=unixepoch(),error=?2,result_manifest_ref=?3 WHERE id=?4 AND status='running'",params![status.text(),error,manifest,id])?==1)
}

/// Append an immutable machine-readable manifest for a completed replay.
/// Reusing a run id is rejected: evidence must never be silently overwritten.
pub fn save_replay_manifest(root: &Path, manifest: &ReplayManifest) -> Result<()> {
    let json = serde_json::to_string_pretty(manifest)?;
    let conn = open_param_db(root)?;
    let inserted = conn.execute(
        "INSERT OR IGNORE INTO research_runs(run_id,symbol,interval,scored_start_ts,scored_end_ts,input_rows,scored_rows,expected_scored_rows,data_hash,manifest_json,created_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
        params![manifest.run_id, manifest.symbol, manifest.interval_minutes as i64,
            manifest.scored_start_ts, manifest.scored_end_ts, manifest.input_rows as i64,
            manifest.scored_rows as i64, manifest.expected_scored_rows as i64,
            manifest.data_hash, json, manifest.created_at_ts],
    )?;
    if inserted == 0 {
        anyhow::bail!("research run id already exists: {}", manifest.run_id);
    }
    let dir = root.join("strategies").join(symbol_slug(&manifest.symbol));
    std::fs::create_dir_all(&dir)?;
    std::fs::write(
        dir.join(format!("replay_manifest_{}.json", manifest.run_id)),
        &json,
    )?;
    Ok(())
}

/// Persist each result domain independently.  A live-paper report can never
/// overwrite in-sample or chronological-validation evidence.
pub fn save_result_ledger(root: &Path, ledger: &ResultLedger) -> Result<()> {
    ledger
        .validate()
        .map_err(|error| anyhow::anyhow!("invalid result ledger: {error}"))?;
    let dir = root.join("result_ledgers");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(ledger.metadata.ledger_kind.file_name());
    std::fs::write(path, serde_json::to_vec_pretty(ledger)?)?;
    Ok(())
}

/// Convenience writer for discovery/research results. Validation and paper
/// callers must provide their own explicit ledger kind and run provenance;
/// they must not be silently downgraded into this ledger.
pub fn save_in_sample_result_ledger(
    root: &Path,
    result: &BacktestResult,
    run_id: &str,
) -> Result<()> {
    let metadata = crate::parity::ResultLedgerMetadata {
        schema_version: 1,
        ledger_kind: ResultLedgerKind::InSample,
        run_id: run_id.to_string(),
        candidate_fingerprint: candidate_fingerprint(
            &result.symbol,
            result.interval,
            &result.params,
        ),
        symbol: result.symbol.clone(),
        interval_minutes: result.interval,
        source_start_ts: None,
        source_end_ts: None,
        scored_start_ts: None,
        scored_end_ts: None,
        source_data_hash: "unspecified".to_string(),
        created_at_ts: chrono::Utc::now().timestamp(),
        parent_run_id: None,
    };
    let ledger = ResultLedger::from_result(metadata, result.clone(), DEFAULT_TESTING_BALANCE)
        .map_err(|error| anyhow::anyhow!(error))?;
    save_result_ledger(root, &ledger)
}

pub fn load_result_ledger(root: &Path, kind: ResultLedgerKind) -> Option<ResultLedger> {
    let path = root.join("result_ledgers").join(kind.file_name());
    let ledger = serde_json::from_slice::<ResultLedger>(&std::fs::read(path).ok()?).ok()?;
    (ledger.metadata.ledger_kind == kind && ledger.validate().is_ok()).then_some(ledger)
}

/// Upserts actual Bybit fills by execution ID; repeated polling is idempotent.
pub fn save_live_execution_fills(root: &Path, fills: &[LiveExecutionFill]) -> Result<()> {
    let mut conn = open_param_db(root)?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    for fill in fills {
        anyhow::ensure!(
            !fill.exec_id.trim().is_empty() && !fill.order_id.trim().is_empty(),
            "fill IDs must not be empty"
        );
        anyhow::ensure!(
            fill.ts_ms >= 0
                && fill.price.is_finite()
                && fill.price > 0.0
                && fill.qty.is_finite()
                && fill.qty > 0.0
                && fill.fee.is_finite()
                && fill.fee >= 0.0,
            "invalid fill {}",
            fill.exec_id
        );
        anyhow::ensure!(
            matches!(
                fill.side.trim().to_ascii_uppercase().as_str(),
                "BUY" | "SELL"
            ),
            "invalid fill side for {}",
            fill.exec_id
        );
        let existing: Option<LiveExecutionFill> = tx
            .query_row(
                "SELECT exec_id,order_id,ts_ms,side,price,qty,fee,is_maker FROM live_execution_fills WHERE exec_id=?1",
                [&fill.exec_id],
                |row| {
                    Ok(LiveExecutionFill {
                        exec_id: row.get(0)?,
                        order_id: row.get(1)?,
                        ts_ms: row.get(2)?,
                        side: row.get(3)?,
                        price: row.get(4)?,
                        qty: row.get(5)?,
                        fee: row.get(6)?,
                        is_maker: row.get::<_, i64>(7)? != 0,
                    })
                },
            )
            .optional()?;
        if let Some(previous) = existing {
            anyhow::ensure!(
                previous == *fill,
                "execution {} changed after persistence",
                fill.exec_id
            );
            continue;
        }
        tx.execute(
            "INSERT INTO live_execution_fills(exec_id,order_id,ts_ms,side,price,qty,fee,is_maker,stored_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,unixepoch())
             ON CONFLICT(exec_id) DO NOTHING",
            params![
                fill.exec_id,
                fill.order_id,
                fill.ts_ms,
                fill.side,
                fill.price,
                fill.qty,
                fill.fee,
                fill.is_maker as i64
            ],
        )?;
    }
    tx.commit()?;
    Ok(())
}

/// Returns every locally persisted fill through the latest completed candle.
/// The local execution ledger is durable; callers use its newest timestamp as
/// the cursor for the next exchange recovery request.
pub fn load_live_execution_fills(root: &Path, anchor_ms: i64) -> Result<Vec<LiveExecutionFill>> {
    let conn = open_param_db(root)?;
    let mut stmt = conn.prepare(
        "SELECT exec_id,order_id,ts_ms,side,price,qty,fee,is_maker FROM live_execution_fills
         WHERE ts_ms >= ?1 AND ts_ms <= ?2 ORDER BY ts_ms ASC, exec_id ASC",
    )?;
    let rows = stmt.query_map(params![0_i64, anchor_ms], |row| {
        Ok(LiveExecutionFill {
            exec_id: row.get(0)?,
            order_id: row.get(1)?,
            ts_ms: row.get(2)?,
            side: row.get(3)?,
            price: row.get(4)?,
            qty: row.get(5)?,
            fee: row.get(6)?,
            is_maker: row.get::<_, i64>(7)? != 0,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Returns the newest persisted execution timestamp, if the ledger is non-empty.
pub fn latest_live_execution_fill_ts(root: &Path) -> Result<Option<i64>> {
    let conn = open_param_db(root)?;
    Ok(
        conn.query_row("SELECT MAX(ts_ms) FROM live_execution_fills", [], |row| {
            row.get(0)
        })?,
    )
}

/// Durable audit marker proving that both directional candidate pools were evaluated.
pub fn record_optimizer_direction_run(
    root: &Path,
    symbol: &str,
    interval: usize,
    direction: &str,
    candidate_count: usize,
) -> Result<()> {
    let conn = open_param_db(root)?;
    conn.execute(
        "INSERT INTO optimizer_direction_runs(symbol,interval,direction,candidate_count,completed_at) VALUES (?1,?2,?3,?4,unixepoch())",
        params![symbol, interval as i64, direction, candidate_count as i64],
    )?;
    Ok(())
}

/// Durable audit record for every qualified interval winner and ranked candidate
/// supplied by an optimization cycle. Results are append-only for later analysis.
pub fn save_winning_strategy(
    root: &Path,
    symbol: &str,
    res: &BacktestResult,
    rank: usize,
    source: &str,
) -> Result<()> {
    let conn = open_param_db(root)?;
    conn.execute(
        "INSERT INTO winning_strategies(symbol,interval,direction,rank,source,params_json,result_json,created_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,unixepoch())",
        params![
            symbol,
            res.interval as i64,
            format!("{:?}", res.params.direction),
            rank as i64,
            source,
            serde_json::to_string(&res.params)?,
            serde_json::to_string(res)?
        ],
    )?;
    Ok(())
}

/// Durable append-only record for an equation rewrite that passed the
/// canonical full-window promotion gate. The rewrite and its search evidence
/// are stored separately from the legacy parameter winner schema so old
/// loaders cannot accidentally activate an equation as ordinary parameters.
pub fn save_equation_winning_strategy(
    root: &Path,
    symbol: &str,
    rewrite: &EquationRewrite,
    result: &BacktestResult,
    evidence_json: &str,
    rank: usize,
    source: &str,
) -> Result<()> {
    let conn = open_param_db(root)?;
    conn.execute(
        "INSERT INTO equation_winning_strategies(symbol,interval,strategy_id,rank,source,rewrite_json,result_json,evidence_json,created_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,unixepoch())",
        params![
            symbol,
            result.interval as i64,
            rewrite.strategy_id,
            rank as i64,
            source,
            serde_json::to_string(rewrite)?,
            serde_json::to_string(result)?,
            evidence_json,
        ],
    )?;
    Ok(())
}

/// Persist the long-only winner. The legacy short arguments remain in the
/// signature for source compatibility with older callers, but are ignored and
/// never serialized.
#[allow(clippy::too_many_arguments)]
pub fn save_unified_strategy_pair(
    root: &Path,
    symbol: &str,
    interval: usize,
    long_params: &StrategyParams,
    _short_params: &StrategyParams,
    _combined: &BacktestResult,
    long_result: &BacktestResult,
    _short_result: &BacktestResult,
    rank: usize,
    source: &str,
) -> Result<()> {
    anyhow::ensure!(
        long_result.params.direction == crate::model::TradeDirection::Long,
        "refusing promotion record without a long-direction result"
    );
    anyhow::ensure!(
        long_result.params == *long_params,
        "promotion record parameters do not match tested result parameters"
    );
    anyhow::ensure!(
        long_result.symbol == symbol && long_result.interval == interval,
        "promotion record identity does not match tested result"
    );
    // A unified record has historically duplicated the long result in its
    // Combined row. Keep that invariant explicit so loaders cannot activate a
    // record whose two durable rows describe different strategies.
    anyhow::ensure!(
        _combined.symbol == symbol && _combined.interval == interval,
        "promotion record combined identity does not match"
    );
    anyhow::ensure!(
        _short_result.symbol == symbol && _short_result.interval == interval,
        "promotion record short identity does not match"
    );
    anyhow::ensure!(
        candidate_fingerprint(symbol, interval, long_params)
            == candidate_fingerprint(
                &long_result.symbol,
                long_result.interval,
                &long_result.params
            ),
        "promotion candidate fingerprint mismatch"
    );
    let mut conn = open_param_db(root)?;
    let transaction = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let created_at = chrono::Utc::now().timestamp();
    let params_json = serde_json::to_string(long_params)?;
    let result_json = serde_json::to_string(long_result)?;
    for direction in ["Long", "Combined"] {
        transaction.execute(
            "INSERT INTO winning_strategies(symbol,interval,direction,rank,source,params_json,result_json,created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            params![symbol, interval as i64, direction, rank as i64, source, params_json, result_json, created_at],
        )?;
    }
    transaction.commit()?;
    Ok(())
}

/// Persist the latest long-only research result for charting/audit.
#[allow(clippy::too_many_arguments)]
pub fn save_unified_strategy_audit(
    root: &Path,
    symbol: &str,
    interval: usize,
    long_params: &StrategyParams,
    _short_params: &StrategyParams,
    _combined: &BacktestResult,
    long_result: &BacktestResult,
    _short_result: &BacktestResult,
) -> Result<()> {
    let conn = open_param_db(root)?;
    let created_at = chrono::Utc::now().timestamp();
    conn.execute(
        "INSERT INTO winning_strategies(symbol,interval,direction,rank,source,params_json,result_json,created_at)
         VALUES (?1,?2,'Long',0,'long_only_audit',?3,?4,?5)",
        params![
            symbol,
            interval as i64,
            serde_json::to_string(long_params)?,
            serde_json::to_string(long_result)?,
            created_at
        ],
    )?;
    conn.execute(
        "INSERT INTO winning_strategies(symbol,interval,direction,rank,source,params_json,result_json,created_at)
         VALUES (?1,?2,'Combined',0,'unified_long_short_audit',?3,?4,?5)",
        params![
            symbol,
            interval as i64,
            serde_json::to_string(long_params)?,
            serde_json::to_string(long_result)?,
            created_at,
        ],
    )?;
    Ok(())
}

/// Loads a persisted, promotion-qualified strategy for an exact interval.
/// Research/config defaults are deliberately not valid backtest-chart inputs.
pub fn load_promoted_params(root: &Path, symbol: &str, interval: usize) -> Option<StrategyParams> {
    // Compatibility API: promotion is now a paired unified result. Return its
    // long side only for legacy callers; paper execution loads both sides.
    load_unified_promoted_params(root, symbol, interval).map(|(long, _short)| long)
}

/// Loads one side of the newest unified promotion-qualified pair. Standalone
/// directional rows are audit-only and can never be activated for paper.
pub fn load_promoted_params_for_direction(
    root: &Path,
    symbol: &str,
    interval: usize,
    direction: crate::model::TradeDirection,
) -> Option<StrategyParams> {
    let (long, _short) = load_unified_promoted_params(root, symbol, interval)?;
    let _ = direction;
    Some(long)
}

/// Immutable promotion evidence. The digest binds the exact replay, research
/// provenance and baseline, including all floating point fields.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct StagedPromotionEvidence {
    pub report: crate::staged_backtester::StagedBacktestReport,
    pub baseline: BacktestResult,
}

fn evidence_digest(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}

impl StagedPromotionEvidence {
    pub fn digest(
        report: &crate::staged_backtester::StagedBacktestReport,
        baseline: &BacktestResult,
    ) -> Result<String> {
        Ok(evidence_digest(&Self::encode(report, baseline)?))
    }

    fn encode(
        report: &crate::staged_backtester::StagedBacktestReport,
        baseline: &BacktestResult,
    ) -> Result<Vec<u8>> {
        #[derive(serde::Serialize)]
        struct Record<'a> {
            report: &'a crate::staged_backtester::StagedBacktestReport,
            baseline: &'a BacktestResult,
        }
        Ok(serde_json::to_vec(&Record { report, baseline })?)
    }

    pub fn save(
        root: &Path,
        report: &crate::staged_backtester::StagedBacktestReport,
        baseline: &BacktestResult,
    ) -> Result<()> {
        let gate = crate::staged_backtester::evaluate_staged_promotion_gate(report, baseline);
        anyhow::ensure!(
            gate.allowed,
            "staged promotion evidence rejected: {}",
            gate.reason
        );
        let bytes = Self::encode(report, baseline)?;
        open_param_db(root)?.execute(
            "INSERT INTO staged_promotion_evidence(digest,evidence) VALUES (?1,?2) ON CONFLICT(digest) DO NOTHING",
            params![evidence_digest(&bytes), bytes],
        )?;
        Ok(())
    }

    pub fn load(root: &Path, digest: &str) -> Result<Self> {
        let bytes: Vec<u8> = open_param_db(root)?.query_row(
            "SELECT evidence FROM staged_promotion_evidence WHERE digest=?1",
            [digest],
            |row| row.get(0),
        )?;
        anyhow::ensure!(
            evidence_digest(&bytes) == digest,
            "staged promotion evidence digest mismatch"
        );
        Ok(serde_json::from_slice(&bytes)?)
    }
}

/// Loads the long-only winner. The tuple return is retained for old callers;
/// both values are the persisted long parameters and no short row is read.
pub fn load_unified_promoted_params(
    root: &Path,
    symbol: &str,
    interval: usize,
) -> Option<(StrategyParams, StrategyParams)> {
    let (stored_interval, long, short, _) = load_latest_unified_promoted(root, symbol)?;
    (stored_interval == crate::optimizer::normalize_strategy_interval(interval))
        .then_some((long, short))
}

/// Loads the newest long-only winner for the symbol. The compatibility tuple
/// repeats the long parameters; no short parameters are persisted or loaded.
///
/// This is intentionally not interval-selected: the latest persisted winner
/// is the source of truth for paper trading.  Incomplete or invalid batches
/// are skipped so a transient/legacy row can never activate a one-sided
/// strategy.
pub fn load_latest_unified_promoted_with_created_at(
    root: &Path,
    symbol: &str,
) -> Option<(usize, StrategyParams, StrategyParams, BacktestResult, i64)> {
    let conn = open_param_db(root).ok()?;
    let cutoff = chrono::Utc::now().timestamp() - 24 * 60 * 60;
    // A Combined row closes a batch. Match its preceding Long row within
    // that batch even when consecutive writes have the same timestamp.
    let mut stmt = conn
        .prepare(
            "SELECT c.created_at,c.interval,l.params_json,l.result_json,c.result_json
         FROM winning_strategies c JOIN winning_strategies l ON l.id = (
             SELECT MAX(p.id) FROM winning_strategies p
             WHERE p.id<c.id AND p.symbol=c.symbol AND p.interval=c.interval
               AND p.source=c.source AND p.rank=c.rank AND p.created_at=c.created_at
               AND p.direction IN ('Long','Combined'))
         WHERE c.symbol=?1 AND c.source IN ('unified_long_short_winner','staged_full_window')
           AND c.created_at>=?2 AND c.direction='Combined' AND l.direction='Long'
         ORDER BY c.created_at DESC,c.id DESC",
        )
        .ok()?;
    let mut rows = stmt.query(params![symbol, cutoff]).ok()?;
    while let Some(row) = rows.next().ok()? {
        let interval = usize::try_from(row.get::<_, i64>(1).ok()?).ok()?;
        let parse_result = |index| {
            serde_json::from_str::<BacktestResult>(row.get_ref(index).ok()?.as_str().ok()?).ok()
        };
        let (Some(long), Some(combined)) = (parse_result(3), parse_result(4)) else {
            continue;
        };
        let Ok(params) =
            serde_json::from_str::<StrategyParams>(row.get_ref(2).ok()?.as_str().ok()?)
        else {
            continue;
        };
        if interval == 35
            && params.direction == crate::model::TradeDirection::Long
            && long.params == params
            && [&long, &combined].iter().all(|r| {
                r.symbol == symbol
                    && r.interval == interval
                    && crate::optimizer::is_promotion_eligible(r)
            })
        {
            return Some((interval, params.clone(), params, combined, row.get(0).ok()?));
        }
    }
    None
}

/// Loads the newest promotion-qualified unified winner without exposing the
/// storage timestamp to legacy callers.
pub fn load_latest_unified_promoted(
    root: &Path,
    symbol: &str,
) -> Option<(usize, StrategyParams, StrategyParams, BacktestResult)> {
    load_latest_unified_promoted_with_created_at(root, symbol)
        .map(|(interval, long, short, result, _created_at)| (interval, long, short, result))
}

/// Loads the newest long-only result. The compatibility tuple repeats it.
pub fn load_latest_unified_directional_results(
    root: &Path,
    symbol: &str,
) -> Option<(BacktestResult, BacktestResult)> {
    let conn = open_param_db(root).ok()?;
    let cutoff = chrono::Utc::now().timestamp() - 24 * 60 * 60;
    let mut stmt = conn
        .prepare(
            "SELECT created_at,direction,result_json FROM winning_strategies
             WHERE symbol=?1 AND source IN ('unified_long_short_winner','staged_full_window','long_only_audit') AND direction='Long' AND created_at>=?2
             ORDER BY created_at DESC,id DESC",
        )
        .ok()?;
    let raw: String = stmt
        .query_row(params![symbol, cutoff], |row| row.get(2))
        .ok()?;
    let long: BacktestResult = serde_json::from_str(&raw).ok()?;
    Some((long.clone(), long))
}

/// Loads the best currently persisted, promotion-qualified BTCUSDT result.
/// The JSON summary is only a cache; SQLite is authoritative and survives a
/// research-cycle reset of `backtest_stats.json`.
pub fn load_promoted_stats(root: &Path, _symbol: &str) -> Option<BacktestStatsRecord> {
    let conn = open_param_db(root).ok()?;
    let mut stmt = conn
        .prepare(
            "SELECT created_at, result_json FROM winning_strategies
             WHERE symbol = ?1 AND source IN ('unified_long_short_winner','staged_full_window') AND direction = 'Combined'
             ORDER BY created_at DESC, rank ASC",
        )
        .ok()?;
    let rows = stmt
        .query_map(params![tr_data::BYBIT_SYMBOL], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })
        .ok()?;
    let mut best: Option<BacktestStatsRecord> = None;
    let mut latest_batch: Option<i64> = None;
    for (created_at, raw) in rows.flatten() {
        let Ok(result) = serde_json::from_str::<BacktestResult>(&raw) else {
            continue;
        };
        if !is_promotion_eligible(&result) {
            continue;
        }
        // Never reinterpret legacy evidence as current production evidence.
        // Normalizing a historical 7m/other-interval row to 35m makes the
        // dashboard display stale results as if they belonged to the active
        // paper strategy. The raw persisted interval must match exactly.
        if result.interval != crate::optimizer::STRATEGY_INTERVALS[0] {
            continue;
        }
        latest_batch.get_or_insert(created_at);
        if Some(created_at) != latest_batch {
            break;
        }
        let (_, _, campaign_profit_factor) = result.campaign_metrics();
        let record = BacktestStatsRecord {
            interval: crate::optimizer::normalize_strategy_interval(result.interval),
            return_pct: result.total_return_pct,
            win_rate: result.win_rate,
            profit_factor: campaign_profit_factor,
            total_trades: result.entry_campaign_count(),
            cum_pnl_usd: result.ending_equity - DEFAULT_TESTING_BALANCE,
            campaign_count: result.entry_campaign_count(),
            fill_count: result.exit_fill_count(),
            build_hash: option_env!("GIT_COMMIT_HASH")
                .unwrap_or("unknown")
                .to_string(),
            config_hash: String::new(),
            recorded_at: created_at,
        };
        let replace = best.as_ref().is_none_or(|current| {
            record.return_pct > current.return_pct
                || (record.return_pct == current.return_pct
                    && record.total_trades > current.total_trades)
        });
        if replace {
            best = Some(record);
        }
    }
    best
}

/// Persist the latest completed result for every tested interval. The global winner is
/// stored separately by `save_backtest_stats`; this table preserves the complete sweep.
pub fn save_interval_evidence(root: &Path, symbol: &str, res: &BacktestResult) -> Result<()> {
    if res.interval != 35 {
        anyhow::bail!(
            "refusing non-production interval evidence: {} minutes",
            res.interval
        );
    }
    let conn = open_param_db(root)?;
    let (campaign_count, _, campaign_profit_factor) = res.campaign_metrics();
    conn.execute(
        "INSERT INTO interval_evidence(symbol,interval,return_pct,win_rate,profit_factor,total_trades,updated_at)
         VALUES (?1,?2,?3,?4,?5,?6,unixepoch())
         ON CONFLICT(symbol,interval) DO UPDATE SET return_pct=excluded.return_pct,
         win_rate=excluded.win_rate, profit_factor=excluded.profit_factor,
         total_trades=excluded.total_trades, updated_at=excluded.updated_at",
        params![
            symbol,
            res.interval as i64,
            res.total_return_pct,
            res.win_rate,
            campaign_profit_factor,
            campaign_count as i64
        ],
    )?;
    Ok(())
}

pub fn save_profitable_params(
    root: &Path,
    _symbol: &str,
    interval: usize,
    params_value: &StrategyParams,
    res: &BacktestResult,
) -> Result<()> {
    if !res.total_return_pct.is_finite() || res.total_return_pct <= 0.0 {
        return Ok(());
    }
    let conn = open_param_db(root)?;
    let campaign_count = res.entry_campaign_count();
    let json = serde_json::to_string(params_value)?;
    conn.execute(
        "INSERT INTO profitable_strategy_params(symbol, interval, params_json, return_pct, total_trades, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, unixepoch())
         ON CONFLICT(symbol, interval, params_json) DO UPDATE SET
           return_pct = MAX(return_pct, excluded.return_pct),
           total_trades = MAX(total_trades, excluded.total_trades),
           updated_at = excluded.updated_at",
        params![tr_data::BYBIT_SYMBOL, interval as i64, json, res.total_return_pct, campaign_count as i64],
    )?;
    Ok(())
}

pub fn load_profitable_params(
    root: &Path,
    _symbol: &str,
    limit: usize,
) -> Vec<ProfitableParamSeed> {
    let Ok(conn) = open_param_db(root) else {
        return Vec::new();
    };
    let Ok(mut stmt) = conn.prepare(
        "SELECT interval, params_json, return_pct, total_trades FROM profitable_strategy_params
         WHERE symbol = ?1 AND return_pct > 0 ORDER BY return_pct DESC, total_trades DESC LIMIT ?2",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map(params![tr_data::BYBIT_SYMBOL, limit as i64], |row| {
        let raw: String = row.get(1)?;
        let parsed = serde_json::from_str::<StrategyParams>(&raw).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(1, rusqlite::types::Type::Text, Box::new(e))
        })?;
        Ok(ProfitableParamSeed {
            interval: row.get::<_, i64>(0)? as usize,
            params: parsed,
            return_pct: row.get(2)?,
            total_trades: row.get::<_, i64>(3)? as usize,
        })
    }) else {
        return Vec::new();
    };
    rows.filter_map(Result::ok).collect()
}

type StatsCacheMap = HashMap<(PathBuf, String), (Instant, Option<BacktestStatsRecord>)>;

static STATS_CACHE: OnceLock<Mutex<StatsCacheMap>> = OnceLock::new();

pub fn save_backtest_stats(root: &Path, symbol: &str, res: &BacktestResult) -> Result<()> {
    // Keep the legacy dashboard cache, but also persist an explicit discovery
    // ledger. Validation and live-paper paths use their own APIs and cannot
    // overwrite this record.
    let _ = save_in_sample_result_ledger(
        root,
        res,
        &format!(
            "in-sample-{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ),
    );
    let slug = symbol_slug(symbol);
    let dir = root.join("strategies").join(&slug);
    std::fs::create_dir_all(&dir)?;
    let cum_pnl_usd = res.trades.iter().map(|t| t.net_pnl).sum::<f64>() + res.funding_pnl;
    let (campaign_count, _, campaign_profit_factor) = res.campaign_metrics();
    let rec = BacktestStatsRecord {
        interval: res.interval,
        return_pct: res.total_return_pct,
        win_rate: res.win_rate,
        profit_factor: campaign_profit_factor,
        total_trades: campaign_count,
        cum_pnl_usd,
        campaign_count: res.entry_campaign_count(),
        fill_count: res.exit_fill_count(),
        build_hash: result_metadata(res).0,
        config_hash: result_metadata(res).1,
        recorded_at: chrono::Utc::now().timestamp(),
    };
    std::fs::write(
        dir.join("backtest_stats.json"),
        serde_json::to_string_pretty(&rec)?,
    )?;
    std::fs::write(
        dir.join("backtest_result_metadata.json"),
        serde_json::json!({
            "symbol": symbol,
            "interval": res.interval,
            "campaign_count": res.entry_campaign_count(),
            "fill_count": res.exit_fill_count(),
            "total_return_pct": res.total_return_pct,
            "win_rate": res.win_rate,
            "profit_factor": res.profit_factor,
            "build_hash": rec.build_hash,
            "config_hash": rec.config_hash,
            "recorded_at": rec.recorded_at,
        })
        .to_string(),
    )?;
    let conn = open_param_db(root)?;
    conn.execute(
        "INSERT INTO best_interval_evidence(symbol,interval,return_pct,win_rate,profit_factor,total_trades,updated_at)
         VALUES (?1,?2,?3,?4,?5,?6,unixepoch())
         ON CONFLICT(symbol) DO UPDATE SET interval=excluded.interval, return_pct=excluded.return_pct,
         win_rate=excluded.win_rate, profit_factor=excluded.profit_factor, total_trades=excluded.total_trades,
         updated_at=excluded.updated_at
         WHERE excluded.return_pct >= best_interval_evidence.return_pct",
        params![
            tr_data::BYBIT_SYMBOL,
            res.interval as i64,
            res.total_return_pct,
            res.win_rate,
            campaign_profit_factor,
            campaign_count as i64
        ],
    )?;
    if let Ok(mut guard) = STATS_CACHE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
    {
        guard.insert((root.to_path_buf(), slug), (Instant::now(), Some(rec)));
    }
    Ok(())
}

/// Removes the UI's current-cycle summary before a new research run starts.
/// Detailed interval/candidate evidence remains in SQLite for auditability.
pub fn clear_backtest_stats(root: &Path, symbol: &str) -> Result<()> {
    let slug = symbol_slug(symbol);
    let path = root
        .join("strategies")
        .join(slug)
        .join("backtest_stats.json");
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    if let Ok(mut guard) = STATS_CACHE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
    {
        guard.insert(
            (root.to_path_buf(), symbol_slug(symbol)),
            (Instant::now(), None),
        );
    }
    Ok(())
}

pub fn load_backtest_stats(root: &Path, symbol: &str) -> Option<BacktestStatsRecord> {
    let slug = symbol_slug(symbol);
    let path = root
        .join("strategies")
        .join(slug)
        .join("backtest_stats.json");
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Cached loader for 60fps UI rendering paths (refreshes at most every 2s).
pub fn load_backtest_stats_cached(root: &Path, symbol: &str) -> Option<BacktestStatsRecord> {
    let slug = symbol_slug(symbol);
    let key = (root.to_path_buf(), slug);
    let cache = STATS_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock()
        && let Some((ts, cached)) = guard.get(&key)
        && ts.elapsed() < Duration::from_secs(2)
    {
        return cached.clone();
    }
    let loaded = load_backtest_stats(root, symbol);
    if let Ok(mut guard) = cache.lock() {
        guard.insert(key, (Instant::now(), loaded.clone()));
    }
    loaded
}

/// Maps the active BTC symbol to its canonical strategy folder slug.
pub fn symbol_slug(symbol: &str) -> String {
    let _ = symbol;
    "US-BTCUSDT".to_string()
}

pub fn slug_to_symbol(slug: &str) -> String {
    if slug == "US-BTCUSDT" {
        tr_data::BYBIT_SYMBOL.to_string()
    } else {
        String::new()
    }
}

pub fn load_trading_system(root: &Path) -> Result<TradingSystemConfig> {
    let path = root.join("trading_system.json");
    if path.exists() {
        let content = std::fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let mut config: TradingSystemConfig = serde_json::from_str(&content)
            .with_context(|| format!("failed to parse {}", path.display()))?;
        let original = config.clone();
        config.active_symbol = tr_data::BYBIT_SYMBOL.to_string();
        config.active_symbols = vec![tr_data::BYBIT_SYMBOL.to_string()];
        config.market = "BYBIT_LINEAR".to_string();
        config.minute_intervals = STRATEGY_INTERVALS.to_vec();
        config.mode = "PAPER".to_string();
        config.research_workers = crate::governor::preferred_research_workers();
        // Rewrite stale installs immediately, but do not rewrite this file on
        // every chart frame when it is already canonical.
        if config != original {
            let _ = save_trading_system(root, &config);
        }
        Ok(config)
    } else {
        Ok(TradingSystemConfig::default())
    }
}

fn atomic_write(path: &Path, content: &[u8]) -> Result<()> {
    use std::io::Write;
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp_path = path.with_file_name(format!(".{file_name}.tmp.{}", std::process::id()));
    let write_res = (|| -> Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp_path)?;
        file.write_all(content)?;
        file.sync_all()?;
        std::fs::rename(&tmp_path, path)?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    write_res
}

pub fn save_trading_system(root: &Path, config: &TradingSystemConfig) -> Result<()> {
    std::fs::create_dir_all(root)?;
    let path = root.join("trading_system.json");
    let content = serde_json::to_string_pretty(config)?;
    if std::fs::read_to_string(&path).ok().as_deref() != Some(content.as_str()) {
        atomic_write(&path, content.as_bytes())?;
    }
    Ok(())
}

pub fn strategy_path(root: &Path, symbol: &str) -> PathBuf {
    let slug = symbol_slug(symbol);
    root.join("strategies").join(slug).join("paper.json")
}

pub fn load_symbol_strategy(root: &Path, symbol: &str) -> Result<SymbolPaperConfig> {
    let path = strategy_path(root, symbol);
    if path.exists() {
        let content = std::fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let mut config: SymbolPaperConfig = serde_json::from_str(&content)
            .with_context(|| format!("failed to parse {}", path.display()))?;
        let original = config.clone();
        config.symbol = tr_data::BYBIT_SYMBOL.to_string();
        config.mode = "PAPER".to_string();
        config.interval = STRATEGY_INTERVALS[0];
        // Long-only storage rule: discard any legacy short parameters and
        // rewrite only when the canonical content actually changed.
        if config != original
            || serde_json::from_str::<serde_json::Value>(&content)
                .ok()
                .and_then(|value| value.get("short_params").cloned())
                .is_some()
        {
            let _ = save_symbol_strategy(root, &config);
        }
        Ok(config)
    } else {
        let long_params = StrategyParams {
            direction: crate::model::TradeDirection::Long,
            ..StrategyParams::default()
        };
        Ok(SymbolPaperConfig {
            symbol: tr_data::BYBIT_SYMBOL.to_string(),
            interval: STRATEGY_INTERVALS[0],
            mode: "PAPER".to_string(),
            params: long_params,
            alternative_params: None,
            campaign_replay_origin_ts: None,
            campaign_replay_activation_ts: None,
            staged_evidence_hash: None,
            run_id: "DEFAULT".to_string(),
            updated_at: chrono::Utc::now().to_rfc3339(),
        })
    }
}

pub fn save_symbol_strategy(root: &Path, config: &SymbolPaperConfig) -> Result<()> {
    let mut canonical = config.clone();
    canonical.symbol = tr_data::BYBIT_SYMBOL.to_string();
    canonical.mode = "PAPER".to_string();
    canonical.interval = STRATEGY_INTERVALS[0];
    let path = strategy_path(root, tr_data::BYBIT_SYMBOL);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut value = serde_json::to_value(&canonical)?;
    if let Some(object) = value.as_object_mut() {
        object.remove("short_params");
    }
    let content = serde_json::to_string_pretty(&value)?;
    if std::fs::read_to_string(&path).ok().as_deref() != Some(content.as_str()) {
        atomic_write(&path, content.as_bytes())?;
    }
    Ok(())
}

pub fn list_configured_symbols(root: &Path) -> Vec<String> {
    let dir = root.join("strategies");
    let mut symbols = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            if entry.path().is_dir()
                && let Some(name) = entry.file_name().to_str()
            {
                let sym = slug_to_symbol(name);
                if !sym.is_empty() {
                    symbols.push(sym);
                }
            }
        }
    }
    symbols.sort();
    symbols
}

#[cfg(test)]
mod profitable_seed_tests {
    use super::*;
    use crate::model::StrategyParams;
    use tr_core::Bar;

    #[test]
    fn candidate_fingerprint_is_stable_and_binds_identity() {
        let params = StrategyParams::default();
        let first = candidate_fingerprint("BTCUSDT", 35, &params);
        let second = candidate_fingerprint("BTCUSDT", 35, &params);
        assert_eq!(first, second);
        assert_eq!(first.len(), 64);
        assert_ne!(first, candidate_fingerprint("BTCUSDT", 60, &params));
        assert_ne!(first, candidate_fingerprint("ETHUSDT", 35, &params));
        let mut changed = params.clone();
        changed.take_profit_pct += 0.001;
        assert_ne!(first, candidate_fingerprint("BTCUSDT", 35, &changed));
    }

    #[test]
    fn profitable_params_round_trip_through_bars_db() {
        let root = std::env::temp_dir().join(format!("qfex_seed_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut result = crate::backtest::run_backtest(
            "BTCUSDT",
            35,
            &[Bar::new(0, 100.0, 101.0, 99.0, 100.5, 1.0); 40],
            &StrategyParams::default(),
            100.0,
            0.95,
            2.0,
            0.0,
        );
        result.total_trades = 35;
        result.total_return_pct = 2.5;
        save_profitable_params(&root, "BTCUSDT", 35, &StrategyParams::default(), &result).unwrap();
        let seeds = load_profitable_params(&root, "BTCUSDT", 10);
        assert_eq!(seeds.len(), 1);
        assert_eq!(seeds[0].interval, 35);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn paper_config_drops_legacy_short_params() {
        let root = std::env::temp_dir().join(format!("paper_config_pair_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let config = SymbolPaperConfig {
            symbol: tr_data::BYBIT_SYMBOL.to_string(),
            interval: 35,
            mode: "PAPER".to_string(),
            params: StrategyParams::default(),
            alternative_params: None,
            campaign_replay_origin_ts: Some(1_700_000_000),
            campaign_replay_activation_ts: Some(1_700_001_800),
            staged_evidence_hash: None,
            run_id: "PAIR-TEST".to_string(),
            updated_at: String::new(),
        };
        save_symbol_strategy(&root, &config).unwrap();
        let loaded = load_symbol_strategy(&root, tr_data::BYBIT_SYMBOL).unwrap();
        let raw = std::fs::read_to_string(strategy_path(&root, tr_data::BYBIT_SYMBOL)).unwrap();
        assert!(!raw.contains("short_params"));
        assert_eq!(loaded.interval, STRATEGY_INTERVALS[0]);
        assert_eq!(loaded.params.direction, crate::model::TradeDirection::Long);
        assert_eq!(loaded.campaign_replay_origin_ts, Some(1_700_000_000));
        let _ = std::fs::remove_dir_all(root);
    }

    fn qualified_winner(params: &StrategyParams) -> BacktestResult {
        BacktestResult {
            symbol: tr_data::BYBIT_SYMBOL.to_string(),
            interval: 35,
            params: params.clone(),
            trades: (0..4)
                .map(|index| crate::model::Trade {
                    entry_time: (100 + index * 10).to_string(),
                    exit_time: (200 + index * 10).to_string(),
                    entry_price: 100.0,
                    exit_price: 101.0,
                    qty: 1.0,
                    gross_pnl: 1.0,
                    costs: 0.0,
                    net_pnl: 1.0,
                    return_pct: 1.0,
                    reason: "TP".into(),
                    strategy_snapshot: None,
                })
                .collect(),
            total_return_pct: 1.0,
            win_rate: 100.0,
            profit_factor: 99.9,
            max_drawdown: 0.0,
            total_trades: 4,
            sharpe: 1.0,
            ending_equity: 101.0,
            funding_pnl: 0.0,
            opportunity_count: 0,
        }
    }

    #[test]
    fn persisted_staged_evidence_binds_grid_window_baseline_and_replay() {
        use crate::alternative_grid::AlternativeGridParams;
        use crate::staged_backtester::{
            STAGED_REQUIRED_CANDLE_COUNT, StagedBacktestConfig, StagedMetrics, attach_paper_parity,
            run_staged_backtest,
        };
        let root =
            std::env::temp_dir().join(format!("staged_evidence_digest_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let grid = AlternativeGridParams::default();
        let config = StagedBacktestConfig {
            baseline: grid.clone(),
            entry_candidates: grid.entries.clone(),
            exit_candidates: grid.exits.clone(),
            exit_combinations: Vec::new(),
            combination_candidates: vec![grid],
            capital: 100.0,
            allocation: 0.9,
            commission: 0.001,
            slippage_bps: 2.0,
        };
        let bars: Vec<_> = (0..STAGED_REQUIRED_CANDLE_COUNT)
            .map(|i| {
                Bar::new(
                    1_700_000_080 + i as i64 * 2100,
                    100.0,
                    101.0,
                    99.0,
                    100.5,
                    1.0,
                )
            })
            .collect();
        let mut report = run_staged_backtest(tr_data::BYBIT_SYMBOL, &bars, &config).unwrap();
        let mut baseline = report.full_window.result.clone();
        baseline.total_return_pct = 0.0;
        report.full_window.result = qualified_winner(&StrategyParams::default());
        report.full_window.result.trades[0].net_pnl = -0.25;
        report.full_window.metrics = StagedMetrics::from(&report.full_window.result);
        report.research_leader_id = Some(report.full_window.candidate_id.clone());
        report.cost_robustness.result = report.full_window.result.clone();
        report.cost_robustness.metrics = StagedMetrics::from(&report.cost_robustness.result);
        let paper_result = report.full_window.result.clone();
        attach_paper_parity(&mut report, &paper_result, 100.0).unwrap();
        for candidate in report
            .entry_search
            .iter_mut()
            .chain(&mut report.exit_search)
            .chain(&mut report.combination_search)
        {
            candidate.metrics = report.full_window.metrics.clone();
        }
        StagedPromotionEvidence::save(&root, &report, &baseline).unwrap();
        let digest = StagedPromotionEvidence::digest(&report, &baseline).unwrap();
        let stored = StagedPromotionEvidence::load(&root, &digest).unwrap();
        assert_eq!(
            StagedPromotionEvidence::digest(&stored.report, &stored.baseline).unwrap(),
            digest
        );
        for change in 0..4 {
            let mut other = report.clone();
            let mut other_baseline = baseline.clone();
            match change {
                0 => other.full_window.params.levels += 1,
                1 => other.candle_data_hash.push('x'),
                2 => other_baseline.total_return_pct += 0.1,
                _ => other.full_window.result.trades[0].net_pnl -= 0.01,
            }
            let other_digest = StagedPromotionEvidence::digest(&other, &other_baseline).unwrap();
            assert!(StagedPromotionEvidence::load(&root, &other_digest).is_err());
        }
        open_param_db(&root)
            .unwrap()
            .execute("UPDATE staged_promotion_evidence SET evidence=x'00'", [])
            .unwrap();
        assert!(StagedPromotionEvidence::load(&root, &digest).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn staged_winners_round_trip_with_losing_fills_and_same_second_writes() {
        let root =
            std::env::temp_dir().join(format!("staged_winner_roundtrip_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let symbol = tr_data::BYBIT_SYMBOL;
        let params = StrategyParams::default();
        let mut result = qualified_winner(&params);
        result.trades[0].net_pnl = -0.5;
        for ret in [2.0, 3.0, -1.0] {
            result.total_return_pct = ret;
            save_unified_strategy_pair(
                &root,
                symbol,
                35,
                &params,
                &params,
                &result,
                &result,
                &result,
                0,
                "staged_full_window",
            )
            .unwrap();
        }
        open_param_db(&root)
            .unwrap()
            .execute(
                "UPDATE winning_strategies SET created_at=?1",
                [chrono::Utc::now().timestamp()],
            )
            .unwrap();
        let (_, _, _, replay) = load_latest_unified_promoted(&root, symbol).unwrap();
        result.total_return_pct = 3.0;
        assert_eq!(
            serde_json::to_vec(&replay).unwrap(),
            serde_json::to_vec(&result).unwrap()
        );
        assert_eq!(
            load_unified_promoted_params(&root, symbol, 35).unwrap().0,
            params
        );
        assert_eq!(load_promoted_stats(&root, symbol).unwrap().return_pct, 3.0);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failed_combined_insert_rolls_back_directional_winner() {
        let root =
            std::env::temp_dir().join(format!("staged_pair_rollback_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let conn = open_param_db(&root).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER reject_combined BEFORE INSERT ON winning_strategies
            WHEN NEW.direction='Combined' BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
        )
        .unwrap();
        let params = StrategyParams::default();
        let result = qualified_winner(&params);
        assert!(
            save_unified_strategy_pair(
                &root,
                tr_data::BYBIT_SYMBOL,
                35,
                &params,
                &params,
                &result,
                &result,
                &result,
                0,
                "staged_full_window"
            )
            .is_err()
        );
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM winning_strategies", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 0);
        drop(conn);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn created_at_is_available_to_prevent_stale_sqlite_shadowing() {
        let root =
            std::env::temp_dir().join(format!("paper_promotion_precedence_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let params = StrategyParams::default();
        let result = qualified_winner(&params);
        save_unified_strategy_pair(
            &root,
            tr_data::BYBIT_SYMBOL,
            35,
            &params,
            &params,
            &result,
            &result,
            &result,
            0,
            "unified_long_short_winner",
        )
        .unwrap();
        let (_, _, _, _, sqlite_created_at) =
            load_latest_unified_promoted_with_created_at(&root, tr_data::BYBIT_SYMBOL).unwrap();
        let paper_timestamp = chrono::DateTime::parse_from_rfc3339("2099-01-01T00:00:00Z")
            .unwrap()
            .timestamp();
        assert!(paper_timestamp > sqlite_created_at);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn live_fill_ledger_recovers_fills_older_than_24_hours() {
        let root = std::env::temp_dir().join(format!("live_fill_recovery_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let old_ts = 1_000_000_i64;
        save_live_execution_fills(
            &root,
            &[LiveExecutionFill {
                exec_id: "exec-old".into(),
                order_id: "order-old".into(),
                ts_ms: old_ts,
                side: "Buy".into(),
                price: 100.0,
                qty: 0.01,
                fee: 0.01,
                is_maker: false,
            }],
        )
        .unwrap();

        let anchor = old_ts + 48 * 60 * 60 * 1_000;
        let fills = load_live_execution_fills(&root, anchor).unwrap();
        assert_eq!(
            fills.iter().map(|f| f.exec_id.as_str()).collect::<Vec<_>>(),
            vec!["exec-old"]
        );
        assert_eq!(latest_live_execution_fill_ts(&root).unwrap(), Some(old_ts));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn live_fill_ledger_keeps_same_timestamp_executions() {
        let root = std::env::temp_dir().join(format!("live_fill_same_ts_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let ts = 1_000_000_i64;
        save_live_execution_fills(
            &root,
            &[
                LiveExecutionFill {
                    exec_id: "exec-a".into(),
                    order_id: "order".into(),
                    ts_ms: ts,
                    side: "Buy".into(),
                    price: 100.0,
                    qty: 0.01,
                    fee: 0.01,
                    is_maker: false,
                },
                LiveExecutionFill {
                    exec_id: "exec-b".into(),
                    order_id: "order".into(),
                    ts_ms: ts,
                    side: "Sell".into(),
                    price: 101.0,
                    qty: 0.01,
                    fee: 0.01,
                    is_maker: false,
                },
            ],
        )
        .unwrap();
        let fills = load_live_execution_fills(&root, ts).unwrap();
        assert_eq!(fills.len(), 2);
        assert_eq!(latest_live_execution_fill_ts(&root).unwrap(), Some(ts));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn live_fill_ledger_rejects_invalid_and_mutated_execution() {
        let root =
            std::env::temp_dir().join(format!("live_fill_validation_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let fill = LiveExecutionFill {
            exec_id: "e1".into(),
            order_id: "o1".into(),
            ts_ms: 1000,
            side: "Buy".into(),
            price: 100.0,
            qty: 0.1,
            fee: 0.01,
            is_maker: false,
        };
        save_live_execution_fills(&root, std::slice::from_ref(&fill)).unwrap();
        assert!(
            save_live_execution_fills(
                &root,
                &[LiveExecutionFill {
                    price: 101.0,
                    ..fill.clone()
                }]
            )
            .is_err()
        );
        assert!(
            save_live_execution_fills(
                &root,
                &[LiveExecutionFill {
                    qty: f64::NAN,
                    ..fill
                }]
            )
            .is_err()
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn recovery_snapshot_publish_is_atomic_and_round_trips_generation() {
        let root =
            std::env::temp_dir().join(format!("live_recovery_snapshot_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let fill = LiveExecutionFill {
            exec_id: "e1".into(),
            order_id: "o1".into(),
            ts_ms: 1000,
            side: "Buy".into(),
            price: 100.0,
            qty: 0.1,
            fee: 0.01,
            is_maker: false,
        };
        let risk = LivePositionRisk {
            side: "Buy".into(),
            size: 0.1,
            entry_price: 100.0,
            stop_loss: 95.0,
            take_profit: 110.0,
            mark_price: None,
            margin_ratio: None,
            unrealized_pnl: None,
            liquidation_distance: None,
        };
        let published =
            save_live_recovery_snapshot(&root, std::slice::from_ref(&fill), Some(&risk), 2000)
                .unwrap();
        assert_eq!(published.generation, 1);
        assert_eq!(
            load_live_recovery_snapshot(&root, 2000)
                .unwrap()
                .unwrap()
                .risk,
            Some(risk)
        );
        assert!(
            save_live_recovery_snapshot(
                &root,
                &[LiveExecutionFill {
                    exec_id: "bad".into(),
                    qty: f64::NAN,
                    ..fill
                }],
                None,
                3000
            )
            .is_err()
        );
        let recovered = load_live_recovery_snapshot(&root, 2000).unwrap().unwrap();
        assert_eq!(recovered.generation, 1);
        assert_eq!(recovered.cursor_ms, 2000);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn recovery_snapshot_rejects_cursor_generation_mismatch() {
        let root =
            std::env::temp_dir().join(format!("live_recovery_mismatch_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        save_live_recovery_snapshot(&root, &[], None, 2000).unwrap();
        let conn = open_param_db(&root).unwrap();
        conn.execute(
            "UPDATE live_recovery_snapshot SET cursor_ms=3000 WHERE id=1",
            [],
        )
        .unwrap();
        assert!(load_live_recovery_snapshot(&root, 2000).is_err());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn recovery_snapshot_rejects_cursor_regression_and_bounds_fills_to_generation() {
        let root =
            std::env::temp_dir().join(format!("live_recovery_cursor_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let first = LiveExecutionFill {
            exec_id: "first".into(),
            order_id: "order".into(),
            ts_ms: 1000,
            side: "BUY".into(),
            price: 100.0,
            qty: 0.1,
            fee: 0.01,
            is_maker: false,
        };
        let later = LiveExecutionFill {
            exec_id: "later".into(),
            ts_ms: 3000,
            ..first.clone()
        };
        save_live_recovery_snapshot(&root, std::slice::from_ref(&first), None, 2000).unwrap();
        save_live_execution_fills(&root, std::slice::from_ref(&later)).unwrap();

        let current = load_live_recovery_snapshot(&root, 4000).unwrap().unwrap();
        assert_eq!(current.cursor_ms, 2000);
        assert_eq!(
            current
                .fills
                .iter()
                .map(|f| f.exec_id.as_str())
                .collect::<Vec<_>>(),
            vec!["first"]
        );
        assert!(save_live_recovery_snapshot(&root, &[], None, 1500).is_err());
        assert_eq!(
            load_live_recovery_snapshot(&root, 4000)
                .unwrap()
                .unwrap()
                .cursor_ms,
            2000
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn save_replay_manifest_rejects_duplicate_without_overwriting_file() {
        let root = std::env::temp_dir().join(format!("replay_manifest_dup_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let first = ReplayManifest {
            schema_version: 1,
            run_id: "run-1".into(),
            symbol: "BTCUSDT".into(),
            interval_minutes: 35,
            source_interval_seconds: 2100,
            warmup_start_ts: Some(0),
            scored_start_ts: Some(100),
            scored_end_ts: Some(200),
            source_first_ts: Some(0),
            source_last_ts: Some(200),
            input_rows: 10,
            scored_rows: 5,
            scored_interval_rows: 5,
            expected_scored_rows: 5,
            data_hash: "hash-a".into(),
            integrity: crate::parity::DataIntegrityReport {
                valid: true,
                interval_seconds: 2100,
                input_rows: 10,
                duplicate_timestamps: Vec::new(),
                missing_minutes: Vec::new(),
                warmup_start: Some(0),
                scored_start: Some(100),
                scored_end: Some(200),
                forming_bucket_excluded: false,
                timestamps_monotonic: true,
                finite_timestamps: true,
                invalid_rows: Vec::new(),
            },
            taker_fee_rate: 0.00055,
            maker_fee_rate: 0.0002,
            slippage_bps: 2.0,
            funding_event_count: 0,
            funding_pnl: 0.0,
            candidate_count: 1,
            completed_trades: 0,
            entry_campaigns: 0,
            created_at_ts: 1,
        };
        save_replay_manifest(&root, &first).unwrap();
        let file_path = root
            .join("strategies")
            .join(symbol_slug("BTCUSDT"))
            .join("replay_manifest_run-1.json");
        let original_bytes = std::fs::read(&file_path).unwrap();

        let duplicate = ReplayManifest {
            data_hash: "hash-b".into(),
            ..first
        };
        assert!(save_replay_manifest(&root, &duplicate).is_err());
        assert_eq!(std::fs::read(&file_path).unwrap(), original_bytes);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn save_trading_system_creates_root_and_list_configured_symbols_skips_empty() {
        let root = std::env::temp_dir().join(format!("save_sys_root_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let nested = root.join("nested_dir");
        save_trading_system(&nested, &TradingSystemConfig::default()).unwrap();
        assert!(nested.join("trading_system.json").exists());

        std::fs::create_dir_all(nested.join("strategies").join(symbol_slug("BTCUSDT"))).unwrap();
        std::fs::create_dir_all(nested.join("strategies").join("OTHER")).unwrap();
        let symbols = list_configured_symbols(&nested);
        assert_eq!(symbols, vec!["BTCUSDT".to_string()]);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn atomic_write_replaces_target_without_leaving_temp_file() {
        let root = std::env::temp_dir().join(format!("atomic_write_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let target = root.join("config.json");
        atomic_write(&target, br#"{"v":1}"#).unwrap();
        atomic_write(&target, br#"{"v":2}"#).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), r#"{"v":2}"#);
        let entries: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["config.json".to_string()]);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn open_param_db_caches_initialization_per_path() {
        let root = std::env::temp_dir().join(format!("open_param_db_cache_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let conn1 = open_param_db(&root).unwrap();
        drop(conn1);
        let db_path = root.join("bars.sqlite3");
        let cache = INITIALIZED_PARAM_DBS
            .get()
            .expect("INITIALIZED_PARAM_DBS must be initialized");
        assert!(cache.lock().unwrap().contains(&db_path));
        let conn2 = open_param_db(&root).unwrap();
        let count: i64 = conn2
            .query_row("SELECT COUNT(*) FROM profitable_strategy_params", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(count, 0);
        let _ = std::fs::remove_dir_all(root);
    }
}
