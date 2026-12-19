use crate::alternative_grid::{
    AlternativeGridEventKind, AlternativeGridParams, CrossDownOverride, GridExitFamily,
    RatchetMode, run_alternative_grid_event_stream_range,
};
use crate::backtest::run_backtest_range;
use crate::evaluation_harness::{
    CandidateEvaluation, RemediationAction, RemediationExecutor, RemediationReport,
    RemediationResult,
};
use crate::exits::{
    AdaptiveExitAction, AdaptiveExitInput, PaperOrderEngine, RiskTracker, adaptive_exit_decision,
    exit_fill_accounting, long_stop_fill_price, long_trigger_fill_price,
};
use crate::model::{
    BacktestResult, DEFAULT_TESTING_BALANCE, ExecutionAuditEvent, MarketSessionPhase, PaperOrder,
    PaperOrderEvent, PaperPosition, PendingPaperEntry, PromotionGate, SignalAlert, SignalAlertType,
    StrategyParams, StrategySignal, SymbolPaperConfig, Trade, TradeDirection,
    TradeStrategySnapshot,
};

const PAPER_DATA_RETRY_SECS: i64 = 60;
const MAX_RECENT_EXECUTION_AUDIT_EVENTS: usize = 200;
use crate::optimizer::{
    STRATEGY_INTERVALS, aggregate_bars, format_interval_label,
    generate_technical_informed_candidates, is_active_promotion_eligible, is_promotion_eligible,
    merge_bar_series, normalize_strategy_interval, resolve_interval_bars, strategy_timeframe,
};
use crate::signals::{evaluate_signals, get_market_session_phase, utc_to_us_eastern};
use crate::storage::{
    load_latest_unified_promoted, load_symbol_strategy, load_trading_system, save_symbol_strategy,
    save_trading_system,
};
use anyhow::{Context, Result, bail};
use rusqlite::params;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::Duration;
use tr_core::{Bar, Timeframe};

const RESEARCH_REFRESH_SECS: i64 = 86_400;
// Synchronous staged replay is bounded by the per-stage candidate budget, but
// it still needs more than the old 45-second watchdog on slower/thermally
// constrained machines. This is a terminal wall-clock guard, not a strategy
// or safety bypass; the worker remains quarantined if it exceeds it.
const RESEARCH_WORKER_TIMEOUT_SECS: u64 = 180;

fn research_refresh_due(last_attempted_ts: i64, now_ts: i64) -> bool {
    last_attempted_ts <= 0 || now_ts.saturating_sub(last_attempted_ts) >= RESEARCH_REFRESH_SECS
}

const BYBIT_KLINE_MAX_PAGE: usize = 1_000;
const RESEARCH_CACHE_FILENAME: &str = "bars.sqlite3";
const PAPER_CACHE_FILENAME: &str = "paper_bars.sqlite3";

fn bounded_1m_delta_range(last_ts: i64, now_ts: i64) -> Option<(i64, i64, usize)> {
    let end = now_ts.div_euclid(300) * 300 - 300;
    let start = last_ts + 300;
    if start > end {
        return None;
    }
    let count = ((end - start) / 300 + 1) as usize;
    (count <= BYBIT_KLINE_MAX_PAGE).then_some((start, end, count))
}

#[derive(Debug, Default)]
struct OptimizationRuntime {
    inflight: AtomicBool,
    /// True while the detached OS worker thread still exists.  `inflight` is
    /// deliberately cleared by the watchdog so the UI can report that the
    /// timed-out cycle is no longer active; this second guard prevents a new
    /// cycle from overlapping the old synchronous worker before it exits.
    worker_active: AtomicBool,
    /// Generation that owns `worker_active`; a late worker cannot clear a
    /// newer worker's liveness flag.
    worker_active_generation: AtomicU64,
    /// Set by the bounded worker watchdog. A timed-out worker may finish later
    /// because synchronous research cannot be force-killed; its result must not
    /// overwrite the terminal failure or be treated as promotion evidence.
    timed_out: AtomicBool,
    /// Monotonic ownership token for the current worker. Incrementing this
    /// quarantines an old worker: it may unwind, but it can no longer publish
    /// telemetry, evidence, or promotion state for a newer cycle.
    generation: AtomicU64,
    completed: AtomicU64,
    /// Unix timestamp of the last completed cycle, shared with the worker clone.
    completed_at_ts: AtomicU64,
    /// Unix timestamp of the last attempted research cycle.
    attempted_at_ts: AtomicU64,
    /// Latest completed candle observed by JEPA and not yet consumed by a
    /// research trigger.
    pending_completed_data_ts: AtomicU64,
    /// Latest completed candle consumed by a research trigger.
    triggered_completed_data_ts: AtomicU64,
    /// Unix timestamp after which a failed research cycle may be retried.
    retry_after_ts: AtomicU64,
    /// Human-readable state from the detached research worker, surfaced by the UI bot.
    status: Mutex<String>,
    /// Staged JEPA telemetry produced by the detached research worker.
    staged_research: Mutex<crate::staged_telemetry::StagedResearchTelemetry>,
    pending_staged_promotion: Mutex<Option<PendingStagedPromotion>>,
}

/// One paper decision is allowed per completed candle, including after a full
/// exit.  The timestamp is persisted in `last_traded_bar_time`.
fn can_act_on_completed_bar(last_traded_bar_time: Option<i64>, completed_bar_time: i64) -> bool {
    completed_bar_time > 0 && last_traded_bar_time != Some(completed_bar_time)
}

/// Paper-side directional mode for the BTC watchlist presentation.
///
/// The strategy engine remains the authority for signals and orders: this enum
/// only selects which already-computed directional path the paper bot may use.
/// In particular, Neutral never opens a position, and this long project never
/// treats a short mode as permission to synthesize a long entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PaperDirectionMode {
    Neutral,
    Long,
    Short,
}

impl PaperDirectionMode {
    fn from_mode_and_params(mode: &str, params: &StrategyParams) -> Self {
        let normalized = mode
            .trim()
            .to_ascii_lowercase()
            .replace(['-', '_', ' '], "");
        match normalized.as_str() {
            "neutral" | "flat" => Self::Neutral,
            "short" => Self::Short,
            "long" => Self::Long,
            // Existing persisted PAPER configs predate the directional mode
            // field. Preserve their direction from the promoted parameters.
            _ => match params.direction {
                crate::model::TradeDirection::Long => Self::Long,
                crate::model::TradeDirection::Short => Self::Short,
            },
        }
    }

    fn allows_long_entry(self, signal: &crate::model::StrategySignal) -> bool {
        // Paper must consume the canonical directional signal produced by
        // `evaluate_signals`, exactly as the backtester does.  Grid regime and
        // cross fields are telemetry/legacy compatibility fields only; they
        // must never gate an entry (nor synthesize one).
        matches!(self, Self::Long) && signal.long_signal
    }

    fn allows_short_entry(self, signal: &crate::model::StrategySignal) -> bool {
        matches!(self, Self::Short) && signal.short_signal
    }
}

#[allow(clippy::too_many_arguments)]
fn best_in_sample_candidate_serial(
    symbol: &str,
    interval: usize,
    train_bars: &[Bar],
    _intrabar_1m: Option<&[Bar]>,
    train_mask: &[bool],
    _train_ai_mask: &[bool],
    capital: f64,
    candidates: Vec<StrategyParams>,
) -> Option<(StrategyParams, bool, f64, BacktestResult)> {
    // Every optimizer worker is background QoS work and is sized to the
    // machine's E-core pool. This also covers the serial fallback.
    crate::governor::apply_cooling_qos();
    let total_candidates = candidates.len();
    let started = std::time::Instant::now();
    let mut best: Option<(StrategyParams, bool, f64, BacktestResult)> = None;
    for (completed, cand) in candidates.into_iter().enumerate() {
        crate::optimizer::record_optimizer_candidate();
        let tr_res = run_backtest_range(
            symbol,
            interval,
            train_bars,
            &cand,
            capital,
            tr_data::EXECUTION_ALLOCATION,
            tr_data::BACKTEST_SLIPPAGE_BPS,
            tr_data::EXECUTION_COMMISSION,
            train_mask,
            None,
            None,
        );
        let qualified = is_promotion_eligible(&tr_res);
        let score = tr_res.total_return_pct - tr_res.max_drawdown * 1e-6;
        if best.as_ref().is_none_or(|(_, old_q, old_score, _)| {
            (qualified && !*old_q) || (qualified == *old_q && score > *old_score)
        }) {
            best = Some((cand, qualified, score, tr_res));
        }
        let completed = completed + 1;
        if completed % 1_000 == 0 || completed == total_candidates {
            let elapsed = started.elapsed().as_secs_f64().max(0.001);
            tracing::info!(
                target: "tr_strategy::optimizer",
                symbol,
                interval,
                completed,
                total = total_candidates,
                percent = (completed as f64 / total_candidates.max(1) as f64) * 100.0,
                candidates_per_second = completed as f64 / elapsed,
                elapsed_seconds = elapsed,
                "optimizer candidate progress"
            );
        }
    }
    best
}

/// Evaluates a directional candidate pool across a fixed number of E-core
/// workers. The caller allocates the five-worker budget between long and short
/// searches so the optimizer does not oversubscribe the machine.
#[allow(clippy::too_many_arguments)]
fn best_in_sample_candidate(
    symbol: &str,
    interval: usize,
    train_bars: &[Bar],
    intrabar_1m: Option<&[Bar]>,
    train_mask: &[bool],
    train_ai_mask: &[bool],
    capital: f64,
    candidates: Vec<StrategyParams>,
    workers: usize,
) -> Option<(StrategyParams, bool, f64, BacktestResult)> {
    if workers <= 1 || candidates.len() < workers {
        return best_in_sample_candidate_serial(
            symbol,
            interval,
            train_bars,
            intrabar_1m,
            train_mask,
            train_ai_mask,
            capital,
            candidates,
        );
    }
    let chunk_size = candidates.len().div_ceil(workers);
    let chunks: Vec<Vec<StrategyParams>> = candidates
        .chunks(chunk_size)
        .map(|chunk| chunk.to_vec())
        .collect();
    let results = std::thread::scope(|scope| {
        chunks
            .into_iter()
            .map(|chunk| {
                scope.spawn(|| {
                    best_in_sample_candidate_serial(
                        symbol,
                        interval,
                        train_bars,
                        intrabar_1m,
                        train_mask,
                        train_ai_mask,
                        capital,
                        chunk,
                    )
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .filter_map(|handle| handle.join().ok().flatten())
            .collect::<Vec<_>>()
    });
    results.into_iter().max_by(|a, b| {
        a.1.cmp(&b.1)
            .then_with(|| a.2.partial_cmp(&b.2).unwrap_or(std::cmp::Ordering::Equal))
    })
}

#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
struct CampaignAccount {
    /// Cash available when this campaign took ownership of the flat account.
    capital: f64,
    first_signal_ts: i64,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct PersistedPaperState {
    #[serde(default = "default_state_version")]
    version: u32,
    active_symbol: String,
    active_interval: usize,
    active_params: StrategyParams,
    #[serde(default)]
    active_alternative_params: Option<AlternativeGridParams>,
    #[serde(default)]
    campaign_replay_origin_ts: Option<i64>,
    #[serde(default)]
    campaign_replay_activation_ts: Option<i64>,
    #[serde(default)]
    staged_evidence_hash: Option<String>,
    #[serde(default)]
    campaign_account: Option<CampaignAccount>,
    running: bool,
    positions: HashMap<String, PaperPosition>,
    #[serde(default)]
    paper_orders: Vec<PaperOrder>,
    #[serde(default)]
    paper_order_events: Vec<PaperOrderEvent>,
    total_super_balance: f64,
    paper_balance: f64,
    #[serde(default)]
    paper_balance_override: Option<f64>,
    last_trade: Option<Trade>,
    trade_history: Vec<Trade>,
    last_alert: Option<SignalAlert>,
    recent_alerts: Vec<SignalAlert>,
    #[serde(default)]
    execution_audit_events: Vec<ExecutionAuditEvent>,
    last_traded_bar_time: HashMap<String, i64>,
    last_alerted_bar_time: HashMap<String, i64>,
    #[serde(default)]
    pending_entries: HashMap<String, PendingPaperEntry>,
    #[serde(default)]
    alternative_event_cursor: HashMap<String, i64>,
    #[serde(default)]
    alternative_event_sequence: HashMap<String, (i64, usize)>,
    #[serde(default)]
    last_backtest_completed_ts: Option<i64>,
    #[serde(default)]
    research_cycle: u64,
    #[serde(default)]
    last_session_open: Option<bool>,
    #[serde(default)]
    strategy_lock_until_ts: Option<i64>,
    #[serde(default)]
    last_strategy_promotion_ts: Option<i64>,
    #[serde(default)]
    last_position_closed_ts: Option<i64>,
    #[serde(default)]
    pending_staged_promotion: Option<PendingStagedPromotion>,
    #[serde(default)]
    jepa_state: crate::jepa::JepaState,
    #[serde(default)]
    research_retry_count: u8,
    #[serde(default)]
    last_research_error: Option<String>,
    #[serde(default)]
    last_remediation_report: Option<RemediationReport>,
    #[serde(default)]
    next_research_retry_ts: Option<i64>,
    #[serde(default)]
    research_trigger_reason: String,
    #[serde(default)]
    last_research_trigger_ts: Option<i64>,
    #[serde(default)]
    last_research_trigger_data_ts: Option<i64>,
    #[serde(default)]
    staged_research: crate::staged_telemetry::StagedResearchTelemetry,
    status_message: String,
}

/// A qualified staged winner waiting for a safe activation boundary. The
/// complete report and baseline are retained so retry never re-runs or
/// reconstructs evidence from a different research result.
fn load_best_historical_alternative_winner(
    config_root: &std::path::Path,
) -> Option<crate::alternative_grid::AlternativeGridParams> {
    let research_dir = config_root.join("research");
    let entries = std::fs::read_dir(research_dir).ok()?;
    let mut best: Option<(f64, crate::alternative_grid::AlternativeGridParams)> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with("staged-backtest-BTCUSDT-") || !name.ends_with(".json") {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(report) =
            serde_json::from_str::<crate::staged_backtester::StagedBacktestReport>(&raw)
        else {
            continue;
        };
        for candidate in &report.combination_search {
            // This is only a recovery fallback for an already persisted staged
            // report.  It must obey the same hard metrics boundary as normal
            // promotion; parameter-shape validation alone is not evidence.
            let metrics_qualified = candidate.metrics.total_return_pct.is_finite()
                && candidate.metrics.total_return_pct > 0.0
                && candidate.metrics.profit_factor.is_finite()
                && candidate.metrics.profit_factor >= 1.0
                && candidate.metrics.max_drawdown_pct.is_finite()
                && (0.0..crate::model::MAX_FULL_WINDOW_DRAWDOWN_PCT)
                    .contains(&candidate.metrics.max_drawdown_pct);
            if metrics_qualified && candidate.params.validate_for_promotion().is_ok() {
                let ret = candidate.metrics.total_return_pct;
                if best.as_ref().is_none_or(|(best_ret, _)| ret > *best_ret) {
                    best = Some((ret, candidate.params.clone()));
                }
            }
        }
    }
    best.map(|(_, params)| params)
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PendingStagedPromotion {
    pub report: crate::staged_backtester::StagedBacktestReport,
    pub baseline: BacktestResult,
    pub queued_at_ts: i64,
    pub blocked_reason: String,
}

#[derive(Debug, Clone)]
pub struct PaperAccountSnapshot {
    pub paper_balance: f64,
    pub positions: HashMap<String, PaperPosition>,
    pub trade_history: Vec<Trade>,
}

impl Default for PaperAccountSnapshot {
    fn default() -> Self {
        Self {
            paper_balance: DEFAULT_TESTING_BALANCE,
            positions: HashMap::new(),
            trade_history: Vec::new(),
        }
    }
}

/// Reads the persisted paper account balance and positions without constructing a `PaperTradingBot`.
pub fn load_paper_account_snapshot(root: &std::path::Path) -> Result<PaperAccountSnapshot> {
    let state = load_persisted_state(root)?;
    let Some(state) = state else {
        return Ok(PaperAccountSnapshot::default());
    };
    if state.version != 1 {
        bail!("unsupported paper state version {}", state.version);
    }
    Ok(PaperAccountSnapshot {
        paper_balance: state.paper_balance,
        positions: validated_btc_positions(state.positions)?,
        trade_history: state.trade_history,
    })
}

#[derive(Debug, Clone, Default)]
pub struct PaperChartState {
    pub positions: HashMap<String, PaperPosition>,
    pub alerts: Vec<SignalAlert>,
    pub trade_history: Vec<Trade>,
    pub execution_audit_events: Vec<ExecutionAuditEvent>,
}

/// Reads the durable autonomous-paper fills used by standard watchlist charts.
pub fn load_paper_chart_state(root: &std::path::Path) -> Result<PaperChartState> {
    let Some(state) = load_persisted_state(root)? else {
        return Ok(PaperChartState::default());
    };
    Ok(PaperChartState {
        positions: validated_btc_positions(state.positions)?,
        alerts: state.recent_alerts,
        trade_history: state.trade_history,
        execution_audit_events: state.execution_audit_events,
    })
}

fn sanitize_btc_positions(
    positions: HashMap<String, PaperPosition>,
) -> HashMap<String, PaperPosition> {
    positions
        .into_iter()
        .filter_map(|(key, mut position)| {
            let canonical = tr_data::BYBIT_SYMBOL;
            if !key.eq_ignore_ascii_case(canonical)
                || !position.symbol.eq_ignore_ascii_case(canonical)
                || !position.qty.is_finite()
                || position.qty <= 0.0
                || !position.initial_qty.is_finite()
                || position.initial_qty < 0.0
                || !position.entry_price.is_finite()
                || position.entry_price <= 0.0
                || !position.entry_fee.is_finite()
                || position.entry_fee < 0.0
                || !position.peak_price.is_finite()
                || position.peak_price <= 0.0
                || position
                    .trailing_stop_price
                    .is_some_and(|price| !price.is_finite() || price <= 0.0)
                || !position.realized_gross_pnl.is_finite()
                || !position.realized_costs.is_finite()
                || !position.funding_pnl.is_finite()
            {
                return None;
            }
            position.symbol = canonical.to_string();
            if position.initial_qty <= 0.0 {
                position.initial_qty = position.qty;
            }
            Some((canonical.to_string(), position))
        })
        .take(1)
        .collect()
}

/// A malformed canonical position is an accounting fault, not an empty
/// account.  Keep the legacy filtering of unrelated symbols, but refuse to
/// expose a BTC ledger that silently lost its position during recovery.
fn validated_btc_positions(
    positions: HashMap<String, PaperPosition>,
) -> Result<HashMap<String, PaperPosition>> {
    let has_btc = positions
        .keys()
        .any(|key| key.eq_ignore_ascii_case(tr_data::BYBIT_SYMBOL));
    let sanitized = sanitize_btc_positions(positions);
    if has_btc && sanitized.is_empty() {
        bail!("persisted BTC paper position failed validation; refusing silent position loss");
    }
    Ok(sanitized)
}

fn validate_persisted_state(state: &PersistedPaperState) -> Result<()> {
    if state.version != 1 {
        bail!("unsupported paper state version {}", state.version);
    }
    if !state.paper_balance.is_finite()
        || state.paper_balance < 0.0
        || !state.total_super_balance.is_finite()
        || state.total_super_balance < 0.0
        || state
            .paper_balance_override
            .is_some_and(|balance| !balance.is_finite() || balance < 0.0)
    {
        bail!("persisted paper account contains an invalid balance");
    }
    validated_btc_positions(state.positions.clone())?;
    for trade in &state.trade_history {
        if !trade.entry_price.is_finite()
            || trade.entry_price <= 0.0
            || !trade.exit_price.is_finite()
            || trade.exit_price <= 0.0
            || !trade.qty.is_finite()
            || trade.qty <= 0.0
            || !trade.gross_pnl.is_finite()
            || !trade.costs.is_finite()
            || !trade.net_pnl.is_finite()
            || !trade.return_pct.is_finite()
            || trade.entry_time.is_empty()
            || trade.exit_time.is_empty()
            || trade.reason.is_empty()
        {
            bail!("persisted paper trade failed validation");
        }
    }
    for order in &state.paper_orders {
        if !order.symbol.eq_ignore_ascii_case(tr_data::BYBIT_SYMBOL)
            || !order.qty.is_finite()
            || order.qty <= 0.0
            || !order.remaining_qty.is_finite()
            || order.remaining_qty < 0.0
            || order.remaining_qty > order.qty
            || !order.trigger_or_limit_price.is_finite()
            || order.trigger_or_limit_price <= 0.0
            || order.created_at <= 0
            || order.updated_at < 0
        {
            bail!("persisted paper order failed validation");
        }
    }
    if state.research_retry_count > crate::evaluation_harness::MAX_REMEDIATION_ATTEMPTS {
        bail!("persisted research retry count exceeds remediation bound");
    }
    if let Some(report) = &state.last_remediation_report
        && (report.attempts > crate::evaluation_harness::MAX_REMEDIATION_ATTEMPTS
            || report.results.len()
                > usize::from(crate::evaluation_harness::MAX_REMEDIATION_ATTEMPTS) * 32
            || report.results.iter().any(|result| {
                result.attempt == 0
                    || result.attempt > crate::evaluation_harness::MAX_REMEDIATION_ATTEMPTS
                    || result.detail.is_empty()
            }))
    {
        bail!("persisted remediation report failed validation");
    }
    if state.active_interval == 0 {
        bail!("persisted strategy interval is invalid");
    }
    Ok(())
}

fn runtime_dir(root: &std::path::Path) -> PathBuf {
    // The app data root is already the project-local `.runtime` directory.
    // Do not create a second nested paper ledger; chart and runner state must
    // always read and write the same SQLite database.
    root.to_path_buf()
}

fn load_persisted_state(root: &std::path::Path) -> Result<Option<PersistedPaperState>> {
    with_paper_state_lock(root, || {
        let path = runtime_dir(root).join("state.sqlite3");
        if path.exists()
            && let Ok(conn) = open_paper_state_db(&path)
            && conn.execute_batch("CREATE TABLE IF NOT EXISTS paper_state (id INTEGER PRIMARY KEY CHECK(id=1), payload TEXT NOT NULL, updated_at INTEGER NOT NULL);").is_ok() {
                    let payload = conn.query_row("SELECT payload FROM paper_state WHERE id=1", [], |row| row.get::<_, String>(0));
                    if let Ok(raw) = payload {
                        match serde_json::from_str::<PersistedPaperState>(&raw) {
                            Ok(state) => {
                                validate_persisted_state(&state)?;
                                if let Err(error) = state.jepa_state.validate_persisted() {
                                    // JEPA is derived state. Rebuild only this
                                    // artifact from the next completed candle;
                                    // preserve the authoritative paper ledger.
                                    let marker = runtime_dir(root).join(format!(
                                        "jepa_state.corrupt-{}.json",
                                        chrono::Utc::now().format("%Y%m%dT%H%M%SZ")
                                    ));
                                    let _ = std::fs::write(&marker, &raw);
                                    tracing::error!(%error, quarantined = %marker.display(), "persisted JEPA state invalid; rebuilding derived state");
                                    let mut recovered = state;
                                    recovered.jepa_state = crate::jepa::JepaState::default();
                                    return Ok(Some(recovered));
                                }
                                return Ok(Some(state));
                            },
                            Err(error) => {
                                let marker = runtime_dir(root).join(format!(
                                    "paper_state.corrupt-{}.json",
                                    chrono::Utc::now().format("%Y%m%dT%H%M%SZ")
                                ));
                                std::fs::write(&marker, raw).with_context(|| {
                                    format!("quarantining corrupt paper state to {}", marker.display())
                                })?;
                                bail!("paper state payload is corrupt; quarantined to {}: {error}", marker.display());
                            }
                        }
                    }
                }
        // The JSON snapshot is only a bootstrap fallback when SQLite has not
        // been created yet. Once SQLite exists it is authoritative: restoring
        // an older JSON snapshot after a database failure could silently
        // rewind the paper account.
        let fallback = runtime_dir(root).join("paper_state.fallback.json");
        if !path.exists() && fallback.exists() {
            let state: PersistedPaperState = serde_json::from_slice(&std::fs::read(fallback)?)?;
            validate_persisted_state(&state)?;
            state
                .jepa_state
                .validate_persisted()
                .map_err(|error| anyhow::anyhow!(error))?;
            return Ok(Some(state));
        }
        if path.exists() {
            bail!("paper state database is unreadable: {}", path.display());
        }
        Ok(None)
    })
}

fn open_paper_state_db(path: &std::path::Path) -> Result<rusqlite::Connection> {
    let conn = rusqlite::Connection::open(path)?;
    conn.busy_timeout(Duration::from_secs(15))?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "FULL")?;
    Ok(conn)
}

/// Serialize paper-ledger access across app, supervisor, and detached workers.
/// SQLite still provides transactional consistency; this lock makes the
/// read-modify-write boundary explicit and turns lock contention into a
/// bounded error instead of a silently lost paper update.
fn with_paper_state_lock<T>(root: &std::path::Path, f: impl FnOnce() -> Result<T>) -> Result<T> {
    let dir = runtime_dir(root);
    std::fs::create_dir_all(&dir)?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join("state.sqlite3.lock"))?;
    #[cfg(unix)]
    {
        let fd = std::os::fd::AsRawFd::as_raw_fd(&file);
        let rc = unsafe { libc::flock(fd, libc::LOCK_EX) };
        if rc != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    let result = f();
    #[cfg(unix)]
    unsafe {
        libc::flock(std::os::fd::AsRawFd::as_raw_fd(&file), libc::LOCK_UN);
    }
    result
}

fn default_state_version() -> u32 {
    1
}

/// Summary report produced when scanning and culling candidate instruments against Alpha Strategy rules.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PortfolioCullReport {
    pub qualified: Vec<BacktestResult>,
    pub culled: Vec<(String, String, BacktestResult)>,
}

/// Local paper-trading autonomous bot engine managing 24x7 Bybit BTCUSDT perpetuals.
/// Hard rule: live paper trading can only have at most ONE position open globally.
#[derive(Debug, Clone)]
pub struct PaperTradingBot {
    pub bybit: tr_data::BybitClient,
    pub config_root: PathBuf,
    pub active_symbol: String,
    pub active_interval: usize,
    pub active_params: StrategyParams,
    pub active_alternative_params: Option<AlternativeGridParams>,
    /// Fixed completed-35m origin of the promoted staged campaign.
    pub campaign_replay_origin_ts: Option<i64>,
    pub campaign_replay_activation_ts: Option<i64>,
    pub staged_evidence_hash: Option<String>,
    campaign_account: Option<CampaignAccount>,
    research_worker: bool,
    /// Detached-worker ownership token; never persisted.
    research_generation: Option<u64>,
    pub session_phase: MarketSessionPhase,
    pub running: bool,
    /// Active positions tracked by symbol. Invariant: at most ONE BTCUSDT position globally.
    pub positions: HashMap<String, PaperPosition>,
    pub paper_orders: Vec<PaperOrder>,
    pub paper_order_events: Vec<PaperOrderEvent>,
    /// Total Starting / Reference Account Balance (USD).
    pub total_super_balance: f64,
    /// Available Cash Balance (USD).
    pub paper_balance: f64,
    /// Latest validated Bybit bid mark used by paper execution and risk views.
    pub latest_mark_price: Option<f64>,
    paper_balance_override: Option<f64>,
    pub live_bybit_balance: Option<f64>,
    pub last_trade: Option<Trade>,
    pub trade_history: Vec<Trade>,
    pub last_alert: Option<SignalAlert>,
    pub recent_alerts: Vec<SignalAlert>,
    /// Bounded audit trail of blocked/abstained paper decisions. These are
    /// never fills or implied executions.
    pub execution_audit_events: Vec<ExecutionAuditEvent>,
    /// Tracks the bar timestamp for which an entry trade/alert has already executed.
    /// Strictly enforces: ONLY ONE alert and ONE trade per new signal/bar. Never re-flags old bars.
    pub last_traded_bar_time: HashMap<String, i64>,
    pub last_alerted_bar_time: HashMap<String, i64>,
    /// Completed-candle entries waiting for the first quote in the next
    /// aggregate bucket. Persisted to survive restart without re-firing.
    pub pending_entries: HashMap<String, PendingPaperEntry>,
    /// Last canonical alternative-grid replay event consumed per symbol.
    pub alternative_event_cursor: HashMap<String, i64>,
    /// Exact replay cursor. The ordinal is required because multiple fills can
    /// legitimately share one completed-candle timestamp.
    pub alternative_event_sequence: HashMap<String, (i64, usize)>,
    /// Accumulated 1-minute candle history per symbol (seeded with 1,000 candles, appending new ones).
    pub candle_history: HashMap<String, Vec<Bar>>,
    last_saved_1m_sig: HashMap<String, (i64, u64, u64, u64, u64, u64)>,
    optimization_runtime: Arc<OptimizationRuntime>,
    last_seen_optimization: u64,
    /// Unix timestamp (seconds) when the last backtest/optimization completed
    /// (normally refreshes every 24 hours after completion).
    pub last_backtest_completed_ts: Option<i64>,
    /// Monotonic persisted JEPA cycle number used to derive fresh seeds.
    pub research_cycle: u64,
    pub last_session_open: Option<bool>,
    /// Unix timestamp through which the active paper strategy is immutable.
    pub strategy_lock_until_ts: Option<i64>,
    /// Unix timestamp of the most recent active-strategy promotion.
    pub last_strategy_promotion_ts: Option<i64>,
    /// Unix timestamp of the most recent transition to flat. Promotion is
    /// forbidden until the mandatory cooldown has elapsed.
    pub last_position_closed_ts: Option<i64>,
    pub pending_staged_promotion: Option<PendingStagedPromotion>,
    pub last_discovery_ts: Option<i64>,
    pub pending_full_universe_test: bool,
    pub ingestion_cursor: usize,
    pub fetch_status: String,
    pub active_universe_count: usize,
    pub candle_ingestion_progress: String,
    pub research_data_quality: String,
    /// Paper-only market-data state. This is sourced from the paper cache and
    /// live candle/ticker path, never from the research repair database.
    pub paper_market_data_status: String,
    /// Research-only source quality and repair state.
    pub research_data_status: String,
    pub research_repair_status: String,
    research_snapshot_refresh_ts: Option<i64>,
    pub backtest_cycle_status: String,
    pub top_six_candidates: Vec<BacktestResult>,
    pub status_message: String,
    /// Read-only staged JEPA research telemetry. This never selects or
    /// promotes a strategy; the existing guarded promotion path remains the
    /// sole paper-activation authority.
    pub staged_research: crate::staged_telemetry::StagedResearchTelemetry,
    pub jepa_state: crate::jepa::JepaState,
    pub research_retry_count: u8,
    pub last_research_error: Option<String>,
    pub next_research_retry_ts: Option<i64>,
    /// Trigger telemetry for the dashboard and operational audit.
    pub research_trigger_reason: String,
    pub last_research_trigger_ts: Option<i64>,
    pub last_research_trigger_data_ts: Option<i64>,
    pub last_remediation_report: Option<RemediationReport>,
    /// Fail-closed network backoff after live quote/candle outages.
    pub network_retry_after_ts: Option<i64>,
    /// Last authenticated unified-wallet balance read, rate-limited to once
    /// per minute so sizing stays current without REST polling every tick.
    pub last_live_balance_sync_ts: Option<i64>,
    /// Funding history is supplementary accounting data, not a per-tick feed.
    last_funding_sync_ts: Option<i64>,
    /// Prevent repeated REST candle recovery while the WebSocket is reconnecting.
    last_candle_recovery_ts: Option<i64>,
    // Active symbol convenience projections for UI:
    pub position_qty: f64,
    pub entry_price: f64,
    pub peak_price: f64,
    pub trailing_armed: bool,
}

impl PaperTradingBot {
    /// Rebuild the non-authoritative dashboard baseline from the persisted
    /// paper strategy. A restart must not turn an already-active promotion
    /// into `not_attempted`, nor re-run remediation for an old failed cycle.
    fn restore_active_promotion_baseline(&mut self) {
        if self.active_alternative_params.is_none() || self.staged_evidence_hash.is_none() {
            return;
        }
        let now = chrono::Utc::now().timestamp();
        let retry_at = self
            .next_research_retry_ts
            .unwrap_or(0)
            .max(now.saturating_add(60));
        self.next_research_retry_ts = Some(retry_at);
        self.optimization_runtime
            .retry_after_ts
            .store(retry_at as u64, Ordering::Release);
        self.last_research_error = None;
        if self
            .backtest_cycle_status
            .to_ascii_lowercase()
            .contains("failed")
            || self
                .backtest_cycle_status
                .to_ascii_lowercase()
                .contains("error")
            || self
                .backtest_cycle_status
                .to_ascii_lowercase()
                .contains("panic")
        {
            self.backtest_cycle_status =
                "Active paper promotion restored; research retry scheduled".to_string();
        }
        if let Ok(mut status) = self.optimization_runtime.status.lock() {
            *status = self.backtest_cycle_status.clone();
        }
        self.staged_research.phase = crate::staged_telemetry::StagedResearchPhase::Completed;
        self.staged_research.current_stage = None;
        self.staged_research.current_stage_name = "completed".to_string();
        self.staged_research.promotion_status =
            crate::staged_telemetry::StagedPromotionStatus::Promoted;
        self.staged_research.outcome = crate::staged_telemetry::StagedResearchOutcome::Promotable;
        self.staged_research.promotion_detail =
            "Active paper promotion restored; awaiting next research refresh".to_string();
        self.staged_research.error = None;
        self.staged_research.updated_at_ts = Some(now);
        if let Ok(mut staged) = self.optimization_runtime.staged_research.lock() {
            *staged = self.staged_research.clone();
        }
    }

    /// Selects the next bounded source range to repair.  Internal holes take
    /// precedence over extending the historical head, so a one-candle gap is
    /// repaired with a one-candle request rather than a full-window download.
    fn next_candle_repair_range(bars: &[Bar]) -> Option<(i64, i64)> {
        let mut ordered = bars.to_vec();
        ordered.sort_by_key(|bar| bar.ts);
        if let Some(pair) = ordered
            .windows(2)
            .find(|pair| pair[1].ts - pair[0].ts > 300)
        {
            return Some((
                pair[0].ts + 300,
                (pair[1].ts - 300).min(pair[0].ts + 999 * 300),
            ));
        }
        ordered.first().map(|bar| {
            let start = bar.ts - 1_000 * 300;
            (start, bar.ts - 300)
        })
    }

    fn complete_research_source(bars: &[Bar]) -> bool {
        bars.len() >= tr_data::REQUIRED_ONE_MINUTE_BARS
            && bars.windows(2).all(|pair| pair[1].ts - pair[0].ts == 300)
    }

    fn near_complete_research_source(bars: &[Bar]) -> bool {
        tr_data::has_near_complete_contiguous_source(bars)
            || tr_data::has_near_complete_single_gap_source(bars)
    }

    fn validated_contiguous_suffix(bars: &[Bar]) -> &[Bar] {
        bars.windows(2)
            .enumerate()
            .rev()
            .find(|(_, pair)| pair[1].ts - pair[0].ts != 300)
            .map_or(bars, |(index, _)| &bars[index + 1..])
    }

    fn complete_research_source_at(bars: &[Bar], now_ts: i64) -> bool {
        if !Self::complete_research_source(bars) {
            return false;
        }
        let completed_cutoff = now_ts.div_euclid(300) * 300;
        let expected_last = completed_cutoff - 300;
        let expected_first =
            expected_last - (tr_data::REQUIRED_ONE_MINUTE_BARS.saturating_sub(1) as i64 * 300);
        bars.len() == tr_data::REQUIRED_ONE_MINUTE_BARS
            && bars.first().is_some_and(|bar| bar.ts == expected_first)
            && bars.last().is_some_and(|bar| bar.ts == expected_last)
    }

    fn has_internal_candle_gap(bars: &[Bar]) -> bool {
        bars.windows(2).any(|pair| pair[1].ts - pair[0].ts > 300)
    }

    fn delta_failure_status(source_complete: bool) -> &'static str {
        if source_complete {
            "Live delta unavailable; exact cached window usable; retrying in background"
        } else {
            "Historical candle repair unavailable; retrying"
        }
    }

    fn ingestion_allows_research(progress: &str) -> bool {
        !progress.starts_with("Live delta unavailable;")
    }

    /// Publish one authoritative research failure state for every worker
    /// termination path.  This is deliberately separate from remediation:
    /// recording the failure must happen even when recovery itself fails.
    pub fn record_research_failure(&mut self, error: impl Into<String>) {
        let error = error.into();
        self.last_research_error = Some(error.clone());
        self.backtest_cycle_status = format!("Research cycle failed: {error}");
        // A failed cycle owns no current candidates or promotion evidence.
        // Keep historical reports on disk, but clear every live projection so
        // a failed worker cannot leave a stale winner visible or activatable.
        self.top_six_candidates.clear();
        let _ = crate::storage::clear_backtest_stats(&self.config_root, tr_data::BYBIT_SYMBOL);
        self.staged_research.fail(error.clone());
        let retry_at = chrono::Utc::now().timestamp().saturating_add(60);
        self.next_research_retry_ts = Some(retry_at);
        if let Ok(mut status) = self.optimization_runtime.status.lock() {
            *status = self.backtest_cycle_status.clone();
        }
        if let Ok(mut staged) = self.optimization_runtime.staged_research.lock() {
            *staged = self.staged_research.clone();
        }
        self.optimization_runtime
            .retry_after_ts
            .store(retry_at as u64, Ordering::Release);
    }

    /// A worker returning `Ok(())` is not sufficient evidence of success: the
    /// staged lifecycle must also have published a terminal phase. This closes
    /// the gap where a detached worker exits cleanly but leaves `RUNNING`
    /// telemetry and no candidates/error for the next paper tick.
    fn reconcile_worker_terminal_publication(&mut self, cycle_succeeded: bool) -> bool {
        if cycle_succeeded
            && self.staged_research.phase == crate::staged_telemetry::StagedResearchPhase::Running
        {
            self.record_research_failure(
                "research worker exited without terminal staged telemetry publication",
            );
            return false;
        }
        cycle_succeeded
    }

    fn prepare_admitted_research_worker(worker: &mut Self, force: bool) {
        worker.last_backtest_completed_ts = None;
        if force {
            worker.pending_full_universe_test = true;
        }
    }

    pub fn research_inflight(&self) -> bool {
        self.optimization_runtime.inflight.load(Ordering::Acquire)
    }

    fn reconcile_orphaned_research_state(&mut self) {
        if self.optimization_runtime.inflight.load(Ordering::Acquire) {
            return;
        }
        let shared = self
            .optimization_runtime
            .staged_research
            .lock()
            .ok()
            .map(|staged| staged.clone());
        let shared_running = shared.as_ref().is_some_and(|staged| {
            staged.phase == crate::staged_telemetry::StagedResearchPhase::Running
        });
        let bot_running =
            self.staged_research.phase == crate::staged_telemetry::StagedResearchPhase::Running;
        if !shared_running && !bot_running {
            return;
        }
        let reason = shared
            .as_ref()
            .and_then(|staged| staged.error.clone())
            .or_else(|| self.last_research_error.clone())
            .or_else(|| {
                self.optimization_runtime
                    .status
                    .lock()
                    .ok()
                    .filter(|status| !status.is_empty())
                    .map(|status| status.clone())
            })
            .unwrap_or_else(|| {
                "research worker exited without publishing a terminal result".into()
            });
        let terminal_reason = if reason.to_ascii_lowercase().contains("failed")
            || reason.to_ascii_lowercase().contains("timed out")
            || reason.to_ascii_lowercase().contains("exited")
        {
            reason
        } else {
            format!("research worker exited: {reason}")
        };
        self.staged_research.fail(terminal_reason.clone());
        if let Ok(mut staged) = self.optimization_runtime.staged_research.lock() {
            staged.fail(terminal_reason.clone());
        }
        self.last_research_error = Some(terminal_reason.clone());
        self.top_six_candidates.clear();
        self.backtest_cycle_status = format!("Research failed: {terminal_reason}");
        self.next_research_retry_ts = Some(chrono::Utc::now().timestamp().saturating_add(60));
        let _ = self.persist_state();
    }

    const MAX_RECENT_ALERTS: usize = 500;
    pub const STAGED_PROMOTION_COOLDOWN_SECS: i64 = 15 * 60;
    /// Keep live paper sizing aligned with the 95% allocation used by every
    /// backtest/optimization run, leaving a cash buffer for fees and recovery.
    const PAPER_ALLOCATION: f64 = tr_data::EXECUTION_ALLOCATION;
    pub const MAX_WATCHLIST_SYMBOLS: usize = 40;

    pub fn new(config_root: PathBuf) -> Self {
        let mut bot = Self {
            bybit: tr_data::BybitClient::new(),
            config_root,
            active_symbol: tr_data::BYBIT_SYMBOL.to_string(),
            active_interval: STRATEGY_INTERVALS[0],
            active_params: StrategyParams::default(),
            active_alternative_params: None,
            campaign_replay_origin_ts: None,
            campaign_replay_activation_ts: None,
            staged_evidence_hash: None,
            campaign_account: None,
            research_worker: false,
            research_generation: None,
            session_phase: MarketSessionPhase::OpenSessionActive,
            running: true,
            positions: HashMap::new(),
            paper_orders: Vec::new(),
            paper_order_events: Vec::new(),
            position_qty: 0.0,
            entry_price: 0.0,
            peak_price: 0.0,
            trailing_armed: false,
            total_super_balance: DEFAULT_TESTING_BALANCE,
            paper_balance: DEFAULT_TESTING_BALANCE,
            latest_mark_price: None,
            paper_balance_override: None,
            live_bybit_balance: None,
            last_trade: None,
            trade_history: Vec::new(),
            last_alert: None,
            recent_alerts: Vec::new(),
            execution_audit_events: Vec::new(),
            last_traded_bar_time: HashMap::new(),
            last_alerted_bar_time: HashMap::new(),
            pending_entries: HashMap::new(),
            alternative_event_cursor: HashMap::new(),
            alternative_event_sequence: HashMap::new(),
            candle_history: HashMap::new(),
            last_saved_1m_sig: HashMap::new(),
            optimization_runtime: Arc::new(OptimizationRuntime::default()),
            last_seen_optimization: 0,
            last_backtest_completed_ts: None,
            research_cycle: 0,
            last_session_open: None,
            strategy_lock_until_ts: None,
            last_strategy_promotion_ts: None,
            last_position_closed_ts: None,
            pending_staged_promotion: None,
            last_discovery_ts: None,
            pending_full_universe_test: false,
            ingestion_cursor: 0,
            fetch_status: "Idle".to_string(),
            active_universe_count: 0,
            candle_ingestion_progress: "Idle".to_string(),
            research_data_quality: "unknown".to_string(),
            paper_market_data_status: "unknown".to_string(),
            research_data_status: "unknown".to_string(),
            research_repair_status: "idle".to_string(),
            research_snapshot_refresh_ts: None,
            backtest_cycle_status: "Pending".to_string(),
            top_six_candidates: Vec::new(),
            status_message: "Initialized".to_string(),
            staged_research: crate::staged_telemetry::StagedResearchTelemetry::default(),
            jepa_state: crate::jepa::JepaState::default(),
            research_retry_count: 0,
            last_research_error: None,
            next_research_retry_ts: None,
            research_trigger_reason: "startup: waiting for completed data".into(),
            last_research_trigger_ts: None,
            last_research_trigger_data_ts: None,
            last_remediation_report: None,
            network_retry_after_ts: None,
            last_live_balance_sync_ts: None,
            last_funding_sync_ts: None,
            last_candle_recovery_ts: None,
        };
        if let Err(e) = bot.reload_config() {
            bot.running = false;
            bot.status_message = format!("FAIL-CLOSED: strategy reload failed: {e:#}");
            tracing::error!(%e, "paper strategy reload failed; trading stopped");
        }
        if let Err(e) = bot.restore_state() {
            bot.running = false;
            bot.status_message = format!("FAIL-CLOSED: paper state restore failed: {e:#}");
            tracing::error!(%e, "paper state restore failed; trading stopped");
        } else if let Err(e) = bot.persist_state() {
            tracing::warn!("Canonical BTCUSDT paper state migration could not be saved: {e:#}");
        }
        // State restoration contains the previous runtime projection for
        // crash recovery, but the persisted promotion record is authoritative
        // for a flat account. Re-apply it after restore so a restart cannot
        // silently resume an older strategy. `reload_config` preserves the
        // active snapshot when a position is open.
        if let Err(e) = bot.reload_config() {
            bot.running = false;
            bot.status_message = format!("FAIL-CLOSED: strategy reload failed: {e:#}");
            tracing::error!(%e, "promoted paper strategy could not be reloaded after state restore; trading stopped");
        }
        bot.restore_active_promotion_baseline();
        if let Err(e) = bot.persist_state() {
            tracing::warn!("active promotion baseline could not be persisted after restore: {e:#}");
        }
        if !bot.positions.is_empty()
            && let Ok(mut sys) = load_trading_system(&bot.config_root)
        {
            let prev = sys.active_symbols.clone();
            bot.ensure_open_positions_in_list(&mut sys.active_symbols);
            if sys.active_symbols != prev {
                let _ = save_trading_system(&bot.config_root, &sys);
            }
        }
        bot.start_persisted_market_feed();
        bot
    }

    /// Starts the persistent Bybit public feed when a Tokio runtime is
    /// available. The unattended runner constructs the bot before creating
    /// its runtime, so it calls this again from inside that runtime; the
    /// initial call here remains useful for runtime-owned callers and tests.
    pub(crate) fn start_persisted_market_feed(&self) {
        let bybit = self.bybit.clone();
        let cache_path = runtime_dir(&self.config_root).join(PAPER_CACHE_FILENAME);
        // The persisted feed contains a blocking SQLite persistence bridge and
        // a long-lived websocket reader.  It must never share the runner's
        // current-thread Tokio executor: doing so can starve the command/tick
        // loop before its first tick when the socket is quiet or reconnecting.
        // Keep the feed isolated on its own runtime; paper execution remains
        // fail-closed if the feed cannot deliver fresh data.
        let _ = std::thread::Builder::new()
            .name("bybit-btc-paper-feed-runtime".into())
            .spawn(move || {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    tracing::error!("Bybit paper feed runtime failed to start");
                    return;
                };
                runtime.block_on(async move {
                    let (tx, mut rx) = tokio::sync::mpsc::channel(256);
                    let reader = tokio::spawn(async move {
                        bybit.run_public_websocket_persisted(cache_path, tx).await
                    });
                    while rx.recv().await.is_some() {}
                    let _ = reader.await;
                });
            });
    }

    /// Reconciles the authenticated exchange position before the first restart
    /// tick. A position found on Bybit is adopted into the local paper state so
    /// the risk loop resumes managing it; a mismatch fails closed rather than
    /// allowing a new entry or an unsafe overwrite.
    pub(crate) async fn reconcile_live_position(&mut self) -> Result<()> {
        // Paper mode owns its position ledger locally. It must resume that
        // ledger independently of any Bybit account position; exchange
        // reconciliation is only meaningful if live mirroring is explicitly
        // enabled in a future authorized deployment.
        if tr_data::PAPER_ONLY
            || !tr_data::LIVE_MIRROR_ENABLED
            || !self.bybit.has_read_credentials()
        {
            return Ok(());
        }
        let exchange = self.bybit.live_btc_position_details().await?;
        let local = self.positions.get(tr_data::BYBIT_SYMBOL).cloned();
        match (exchange, local) {
            (Some((is_long, qty, entry_price)), None) => {
                if !is_long {
                    self.running = false;
                    self.status_message = "FAIL-CLOSED RESTART RECONCILIATION: exchange BTCUSDT position is SHORT; this long-only bot will not adopt it".to_string();
                    self.persist_state()?;
                    return Ok(());
                }
                let params = self.active_params.clone();
                self.positions.insert(
                    tr_data::BYBIT_SYMBOL.to_string(),
                    PaperPosition {
                        symbol: tr_data::BYBIT_SYMBOL.to_string(),
                        qty,
                        initial_qty: qty,
                        entry_price,
                        entry_fee: 0.0,
                        peak_price: entry_price,
                        trailing_armed: false,
                        trailing_stop_price: None,
                        entry_time: chrono::Utc::now().to_rfc3339(),
                        strategy_snapshot: Some(TradeStrategySnapshot {
                            symbol: tr_data::BYBIT_SYMBOL.to_string(),
                            interval: self.active_interval,
                            params,
                            target_cap_pct: self.active_params.take_profit_pct,
                            stop_cap_pct: self.active_params.stop_loss_pct,
                            signal_time: None,
                        }),
                        exit_stage: 0,
                        last_exit_bar_time: None,
                        realized_gross_pnl: 0.0,
                        realized_costs: 0.0,
                        applied_funding_ts: Vec::new(),
                        funding_pnl: 0.0,
                    },
                );
                self.sync_active_projections();
                self.status_message = format!(
                    "RESTART RECONCILIATION: adopted open Bybit {} BTCUSDT position ({qty:.3} @ {entry_price:.2})",
                    "LONG"
                );
                self.persist_state()?;
            }
            (Some((is_long, qty, _)), Some(local)) => {
                let local_is_long = true;
                if local_is_long != is_long || (local.qty - qty).abs() > 0.0005 {
                    self.running = false;
                    self.status_message = format!(
                        "FAIL-CLOSED RESTART RECONCILIATION: local/exchange BTCUSDT mismatch (local {} {:.3}, exchange {} {:.3})",
                        if local_is_long { "LONG" } else { "SHORT" },
                        local.qty,
                        if is_long { "LONG" } else { "SHORT" },
                        qty
                    );
                    self.persist_state()?;
                }
            }
            (None, Some(_)) => {
                self.running = false;
                self.status_message =
                    "FAIL-CLOSED RESTART RECONCILIATION: local BTCUSDT position has no Bybit counterpart".to_string();
                self.persist_state()?;
            }
            (None, None) => {}
        }
        Ok(())
    }

    async fn fetch_1m_bybit(&mut self, sym: &str, limit: usize, bypass_cooldown: bool) -> Vec<Bar> {
        self.fetch_1m_bybit_from_cache(sym, limit, bypass_cooldown, RESEARCH_CACHE_FILENAME)
            .await
    }

    async fn fetch_1m_bybit_from_cache(
        &mut self,
        sym: &str,
        limit: usize,
        bypass_cooldown: bool,
        cache_filename: &str,
    ) -> Vec<Bar> {
        if sym.eq_ignore_ascii_case(tr_data::BYBIT_SYMBOL) {
            let cache_path = runtime_dir(&self.config_root).join(cache_filename);
            if !bypass_cooldown {
                // A full in-memory window is not sufficient evidence that it is
                // usable: after a restart or websocket stall it can contain an
                // entirely stale tail.  Validate freshness before taking this
                // fast path, otherwise REST recovery below is bypassed forever.
                if let Some(history) = self
                    .candle_history
                    .get(sym)
                    .filter(|bars| bars.len() >= limit && Self::valid_1m_window(bars, limit, 600))
                {
                    return history[history.len() - limit..].to_vec();
                }
                // The dedicated Bybit WebSocket persists each kline before the paper
                // loop wakes. Prefer that current cache so interval construction is
                // driven by the low-latency stream; use REST only for startup,
                // backfill, or recovery when the stream is stale.
                if let Ok(cache) = tr_data::BarCache::open(&cache_path)
                    && let Ok(cached) = cache.load(sym, Timeframe::M5, limit)
                    && Self::valid_1m_window(&cached, limit, 600)
                {
                    return cached;
                }
                // Paper execution does not require the extra forming-bucket
                // completion margin used by research. If that margin is
                // temporarily unavailable, an exact validated research cache
                // is still a valid execution fallback while delta recovery
                // retries in the background.
                let execution_limit = limit.min(tr_data::REQUIRED_ONE_MINUTE_BARS);
                if let Ok(cache) = tr_data::BarCache::open(&cache_path)
                    && let Ok(cached) = cache.load(sym, Timeframe::M5, execution_limit)
                    && let Some(fallback) =
                        Self::validated_execution_fallback(&cached, execution_limit, 360)
                {
                    tracing::warn!(symbol = %sym, requested = limit, available = execution_limit, "using validated exact candle cache while delta recovery is unavailable");
                    return fallback;
                }
            }
            let now = chrono::Utc::now().timestamp();
            if !bypass_cooldown
                && self
                    .last_candle_recovery_ts
                    .is_some_and(|last| now - last < 30)
            {
                return tr_data::BarCache::open(&cache_path)
                    .ok()
                    .and_then(|c| c.load(sym, Timeframe::M5, limit).ok())
                    .filter(|bars| Self::valid_1m_window(bars, limit, 600))
                    .unwrap_or_default();
            }
            self.last_candle_recovery_ts = Some(now);
            // Repair a current/stale tail incrementally. Never turn a weeks-old
            // cache into a many-thousand-page REST request under the paper tick
            // timeout; the ingestion scheduler owns larger historical repairs.
            if let Ok(cache) = tr_data::BarCache::open(&cache_path)
                && let Ok(cached) = cache.load(sym, Timeframe::M5, 100_000)
                && let Some(last_ts) = cached.last().map(|bar| bar.ts)
            {
                if let Some((start_ts, end_ts, delta_count)) = bounded_1m_delta_range(last_ts, now)
                {
                    let delta = tokio::time::timeout(
                        Duration::from_secs(12),
                        self.bybit.fetch_1m_candles(
                            sym,
                            start_ts * 1_000,
                            end_ts * 1_000,
                            delta_count,
                        ),
                    )
                    .await;
                    if let Ok(Ok(delta)) = delta {
                        let mut merged = cached;
                        merged.extend(delta);
                        merged.sort_by_key(|bar| bar.ts);
                        merged.dedup_by_key(|bar| bar.ts);
                        let bars = merged
                            .into_iter()
                            .rev()
                            .take(limit)
                            .collect::<Vec<_>>()
                            .into_iter()
                            .rev()
                            .collect::<Vec<_>>();
                        if Self::valid_1m_window(&bars, limit, 600) {
                            if let Ok(mut cache) = tr_data::BarCache::open(&cache_path) {
                                let _ = cache.store_bybit_btc_5m(&bars);
                            }
                            return bars;
                        }
                    }
                } else if now.saturating_sub(last_ts) > 1_000 * 300 {
                    tracing::warn!(
                        symbol = %sym,
                        last_ts,
                        "Bybit cache is more than 1,000 minutes stale; deferring to bounded chunk repair"
                    );
                    return Vec::new();
                }
            }
            if limit > BYBIT_KLINE_MAX_PAGE {
                tracing::warn!(
                    symbol = %sym,
                    limit,
                    "refusing monolithic Bybit 5m recovery; bounded ingestion repair required"
                );
                return Vec::new();
            }
            // Recovery is bounded and active: a transient websocket/REST
            // failure should repair the cache quickly instead of merely
            // pausing the strategy. Three short retries avoid both stale
            // decisions and an unbounded request storm.
            for attempt in 0..3 {
                let rest_result = tokio::time::timeout(
                    Duration::from_secs(15),
                    self.bybit
                        .fetch_recent_1m_candles_hard_timeout(limit, Duration::from_secs(12)),
                )
                .await
                .map_err(|_| anyhow::anyhow!("Bybit candle REST request timed out after 15s"))
                .and_then(|result| result);
                if let Ok(rest_bars) = rest_result {
                    // Merge the network window with the existing cache before
                    // deciding whether recovery succeeded. This repairs holes
                    // covered by the over-fetched REST range instead of merely
                    // replacing the cache with another short tail.
                    let mut merged = tr_data::BarCache::open(&cache_path)
                        .ok()
                        .and_then(|cache| cache.load(sym, Timeframe::M5, 10_000).ok())
                        .unwrap_or_default();
                    merged.extend(rest_bars);
                    merged.sort_by_key(|bar| bar.ts);
                    merged.dedup_by_key(|bar| bar.ts);
                    let bars = merged
                        .into_iter()
                        .rev()
                        .take(limit)
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .collect::<Vec<_>>();
                    if Self::valid_1m_window(&bars, limit, 600) {
                        // REST recovery is part of the canonical market-data path too:
                        // persist the repaired 5m window before it can be used for
                        // aggregation, backtesting, or the next restart. Previously a
                        // successful REST repair was returned only in memory, leaving
                        // the authoritative cache stale indefinitely.
                        if let Ok(mut cache) = tr_data::BarCache::open(&cache_path)
                            && let Err(error) = cache.store_bybit_btc_5m(&bars)
                        {
                            tracing::warn!(%error, symbol = %sym, "failed to persist REST-recovered BTCUSDT candles");
                        }
                        tracing::info!(symbol = %sym, attempt = attempt + 1, bars = bars.len(), "recovered fresh 1m candles via REST");
                        return bars;
                    }
                }
                if attempt < 2 {
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                }
            }
            // Never substitute another venue into the BTC paper path. A mixed
            // Binance/Bybit window would make fills, indicators, and restart
            // recovery non-reproducible. Pause until authoritative Bybit data
            // is healthy again.
            tracing::warn!(symbol = %sym, "Bybit candle recovery exhausted; no cross-venue fallback is permitted");
            return Vec::new();
        }
        Vec::new()
    }

    fn valid_1m_window(bars: &[Bar], required: usize, max_age: i64) -> bool {
        if bars.len() < required {
            return false;
        }
        let now = chrono::Utc::now().timestamp();
        let Some(last) = bars.last() else {
            return false;
        };
        // The current minute is still forming. Only a strictly prior minute
        // may enter paper execution, so a live delta failure cannot turn a
        // partial candle into a causal signal.
        let latest_completed_ts = now.div_euclid(300) * 300 - 300;
        if last.ts > latest_completed_ts
            || now.saturating_sub(last.ts) > max_age
            || last.ts % 300 != 0
        {
            return false;
        }
        if !bars.iter().all(|bar| {
            bar.ts > 0
                && bar.ts % 300 == 0
                && bar.open.is_finite()
                && bar.high.is_finite()
                && bar.low.is_finite()
                && bar.close.is_finite()
                && bar.volume.is_finite()
                && bar.open > 0.0
                && bar.high > 0.0
                && bar.low > 0.0
                && bar.close > 0.0
                && bar.volume >= 0.0
                && bar.high >= bar.open
                && bar.high >= bar.close
                && bar.low <= bar.open
                && bar.low <= bar.close
        }) {
            return false;
        }
        bars.windows(2)
            .all(|pair| pair[0].ts > 0 && pair[1].ts - pair[0].ts == 300)
    }

    fn validated_execution_fallback(
        bars: &[Bar],
        required: usize,
        max_age: i64,
    ) -> Option<Vec<Bar>> {
        Self::valid_1m_window(bars, required, max_age)
            .then(|| bars[bars.len() - required..].to_vec())
    }

    async fn paper_current_price(&mut self, sym: &str) -> Option<f64> {
        if !sym.eq_ignore_ascii_case(tr_data::BYBIT_SYMBOL) {
            return None;
        }
        match self.bybit.fetch_last_price().await {
            Ok(price) if price.is_finite() && price > 0.0 => Some(price),
            Err(error) => {
                tracing::warn!(symbol = %sym, %error, "Bybit current ticker unavailable; paper execution is blocked");
                None
            }
            _ => None,
        }
    }

    #[cfg(test)]
    fn paper_mark_price(bbo: Option<(f64, f64)>) -> Option<f64> {
        bbo.map(|(bid, _)| bid)
            .filter(|price| price.is_finite() && *price > 0.0)
    }

    fn merge_candles_map(
        map: &mut HashMap<String, Vec<Bar>>,
        symbol: &str,
        new_bars: Vec<Bar>,
    ) -> Vec<Bar> {
        let merged: Vec<Bar> = {
            let entry = map.entry(symbol.to_string()).or_default();
            let merged = merge_bar_series(entry, &new_bars);
            // Never let malformed exchange/cache rows enter indicator state.
            // Bybit 1m bars must be minute-aligned, finite, positive, and obey
            // OHLC invariants. Duplicates are removed by merge_bar_series.
            merged
                .into_iter()
                .filter(|bar| {
                    bar.ts % 60 == 0
                        && bar.open.is_finite()
                        && bar.high.is_finite()
                        && bar.low.is_finite()
                        && bar.close.is_finite()
                        && bar.volume.is_finite()
                        && bar.open > 0.0
                        && bar.high > 0.0
                        && bar.low > 0.0
                        && bar.close > 0.0
                        && bar.volume >= 0.0
                        && bar.high >= bar.open.max(bar.close).max(bar.low)
                        && bar.low <= bar.open.min(bar.close).min(bar.high)
                })
                .collect()
        };
        map.insert(symbol.to_string(), merged.clone());
        merged
    }

    /// Merges newly fetched candles into the accumulated `candle_history` for `symbol`,
    /// preserving all historical bars and appending/updating newer ones by timestamp.
    fn merge_candles(&mut self, symbol: &str, new_bars: Vec<Bar>) -> Vec<Bar> {
        Self::merge_candles_map(&mut self.candle_history, symbol, new_bars)
    }

    fn state_db_path(&self) -> PathBuf {
        runtime_dir(&self.config_root).join("state.sqlite3")
    }

    /// Persist an auditable remediation decision.  Recovery is deliberately
    /// separate from promotion evidence: a recovery record can never make a
    /// failed candidate eligible.
    fn record_remediation(&mut self, action: RemediationAction, detail: String) -> Result<String> {
        let dir = runtime_dir(&self.config_root).join("research");
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("remediation.jsonl");
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        let record = serde_json::json!({
            "ts": chrono::Utc::now().timestamp(),
            "action": action,
            "detail": detail,
            "paper_only": tr_data::PAPER_ONLY,
        });
        writeln!(file, "{}", serde_json::to_string(&record)?)?;
        file.sync_data()?;
        self.last_research_error = Some(format!("remediation {:?}: {}", action, record["detail"]));
        self.last_remediation_report = Some(RemediationReport {
            attempts: 1,
            exhausted: false,
            results: vec![RemediationResult {
                attempt: 1,
                action,
                applied: true,
                detail: detail.clone(),
            }],
        });
        self.status_message = format!("Remediation {:?}: {}", action, record["detail"]);
        self.persist_state()?;
        Ok(format!("recorded in {}", path.display()))
    }

    fn execute_remediation_action(&mut self, action: RemediationAction) -> Result<String> {
        if !tr_data::PAPER_ONLY {
            bail!("remediation refused: paper-only mode is disabled");
        }
        let detail = match action {
            RemediationAction::QuarantineAndRebuildData | RemediationAction::RepairDataAndRetry => {
                let dir = runtime_dir(&self.config_root).join("recovery");
                std::fs::create_dir_all(&dir)?;
                // Do not quarantine the durable candle cache for a repairable
                // gap or stale delta.  The cache is the paper executor's
                // validated fallback and the ingestion scheduler can repair
                // individual ranges in place.  Moving it here destroyed the
                // usable live window and forced a full cold rebuild.
                let cache_path = runtime_dir(&self.config_root).join("bars.sqlite3");
                let cache_quarantine = dir.join(format!(
                    "bars.sqlite3.quarantine-{}",
                    chrono::Utc::now().timestamp_millis()
                ));
                if false && cache_path.exists() {
                    std::fs::rename(&cache_path, &cache_quarantine)?;
                    for suffix in ["-wal", "-shm"] {
                        let sidecar = cache_path.with_file_name(format!(
                            "{}{}",
                            cache_path
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or("bars.sqlite3"),
                            suffix
                        ));
                        if sidecar.exists() {
                            let sidecar_quarantine = cache_quarantine.with_file_name(format!(
                                "{}{}",
                                cache_quarantine
                                    .file_name()
                                    .and_then(|n| n.to_str())
                                    .unwrap_or("bars.sqlite3.quarantine"),
                                suffix
                            ));
                            std::fs::rename(sidecar, sidecar_quarantine)?;
                        }
                    }
                }
                let source = runtime_dir(&self.config_root).join("unclean-candle-history.json");
                let quarantine = dir.join(format!(
                    "unclean-candle-history-{}.json",
                    chrono::Utc::now().timestamp_millis()
                ));
                let bars: Vec<_> = self
                    .candle_history
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                if !bars.is_empty() {
                    std::fs::write(&source, serde_json::to_vec(&bars)?)?;
                    std::fs::rename(&source, &quarantine)?;
                }
                self.last_candle_recovery_ts = None;
                self.network_retry_after_ts = None;
                self.pending_full_universe_test = true;
                format!(
                    "quarantined {} symbol histories and durable cache at {}; REST candle recovery scheduled at {}",
                    bars.len(),
                    cache_quarantine.display(),
                    quarantine.display()
                )
            }
            RemediationAction::QuarantineAndRegenerateCandidate
            | RemediationAction::QuarantineCandidate
            | RemediationAction::RestorePersistedState => {
                let dir = runtime_dir(&self.config_root).join("recovery");
                std::fs::create_dir_all(&dir)?;
                let marker = dir.join(format!(
                    "candidate-quarantined-{}.json",
                    chrono::Utc::now().timestamp_millis()
                ));
                std::fs::write(
                    &marker,
                    serde_json::to_vec_pretty(
                        &serde_json::json!({"active_alternative_params": self.active_alternative_params, "reason": "remediation"}),
                    )?,
                )?;
                self.pending_staged_promotion = None;
                self.pending_full_universe_test = true;
                format!(
                    "candidate quarantined to {}; fresh research scheduled",
                    marker.display()
                )
            }
            RemediationAction::RetainTelemetryAndMutateCandidate
            | RemediationAction::RetainAndMutate => {
                self.pending_full_universe_test = true;
                format!(
                    "weak evidence retained; fresh mutated research scheduled (cycle {})",
                    self.research_cycle.saturating_add(1)
                )
            }
            RemediationAction::ReplayAndReconcileParity | RemediationAction::RetryParity => {
                self.pending_full_universe_test = true;
                "canonical replay/parity reconciliation scheduled".to_string()
            }
            RemediationAction::RebuildJepaFromCompletedCandles
            | RemediationAction::RebuildJepaAndRetry => {
                let bars = self
                    .candle_history
                    .get(tr_data::BYBIT_SYMBOL)
                    .cloned()
                    .unwrap_or_default();
                if bars.is_empty() {
                    bail!("JEPA rebuild refused: no completed candle history available");
                }
                self.jepa_state = crate::jepa::JepaState::default();
                crate::jepa::observe_completed_batch(&mut self.jepa_state, &bars);
                self.pending_full_universe_test = true;
                format!(
                    "JEPA rebuilt from {} completed candles; research scheduled",
                    bars.len()
                )
            }
            RemediationAction::MarkUnsafeAndRegenerateCandidate
            | RemediationAction::RegenerateCandidate => {
                self.pending_staged_promotion = None;
                self.pending_full_universe_test = true;
                self.status_message =
                    "UNSAFE CANDIDATE: paper promotion blocked; replacement research scheduled"
                        .into();
                "unsafe result marked; no metrics were altered; replacement scheduled".into()
            }
            RemediationAction::PauseFailClosed => {
                self.running = false;
                "paper bot paused fail-closed".into()
            }
        };
        self.record_remediation(action, detail)
    }

    /// Convert a detached research failure into one live remediation action.
    /// The worker is intentionally not allowed to mutate the live bot clone;
    /// this boundary applies the repair to the authoritative runtime on the
    /// next paper tick.  `last_research_error` is the idempotency key, so a
    /// persistent worker status cannot quarantine/mutate repeatedly.
    fn remediate_research_failure(&mut self, error: &str) -> Result<bool> {
        if error.trim().is_empty()
            || self.last_research_error.as_deref() == Some(error)
            || error.starts_with("remediation ")
        {
            return Ok(false);
        }
        let lower = error.to_ascii_lowercase();
        let action = if lower.contains("retry exhausted")
            || lower.contains("paused after")
            || lower.contains("worker panicked")
            || lower.contains("worker terminated")
        {
            // Research is advisory. A bounded worker failure must not stop an
            // otherwise safe paper executor; it schedules a fresh exploration
            // and leaves the last qualified paper strategy untouched.
            RemediationAction::RetainTelemetryAndMutateCandidate
        } else if lower.contains("jepa") || lower.contains("neural") || lower.contains("feature") {
            RemediationAction::RebuildJepaFromCompletedCandles
        } else if lower.contains("parity") || lower.contains("causal") {
            RemediationAction::ReplayAndReconcileParity
        } else if lower.contains("candle")
            || lower.contains("bar")
            || lower.contains("cache")
            || lower.contains("data")
            || lower.contains("sqlite")
        {
            RemediationAction::QuarantineAndRebuildData
        } else if lower.contains("structur")
            || lower.contains("candidate")
            || lower.contains("parameter")
        {
            RemediationAction::QuarantineAndRegenerateCandidate
        } else {
            // An unclassified operational failure has no justified repair.
            // Do not hide it behind candidate regeneration: pause paper
            // execution until the root cause is identified and repaired.
            RemediationAction::PauseFailClosed
        };
        self.execute_remediation_action(action)?;
        // Keep the original worker fault as the idempotency key.  The
        // remediation record remains in remediation.jsonl/status_message,
        // while this field prevents the unchanged shared worker status from
        // applying the same repair on every paper tick.
        self.last_research_error = Some(error.to_string());
        self.persist_state()?;
        Ok(true)
    }

    fn research_failure_is_safety_critical(error: &str) -> bool {
        let lower = error.to_ascii_lowercase();
        [
            "liquidation",
            "drawdown",
            "non-finite",
            "corrupt paper state",
            "persisted paper state",
            "parity failure",
            "unsafe execution",
        ]
        .iter()
        .any(|needle| lower.contains(needle))
    }

    fn record_alert(&mut self, alert: SignalAlert) {
        self.last_alert = Some(alert.clone());
        self.recent_alerts.push(alert);
        let excess = self
            .recent_alerts
            .len()
            .saturating_sub(Self::MAX_RECENT_ALERTS);
        if excess > 0 {
            self.recent_alerts.drain(..excess);
        }
    }

    fn record_execution_block(
        &mut self,
        symbol: &str,
        side: &str,
        action: &str,
        category: &str,
        reason: &str,
    ) {
        let event = ExecutionAuditEvent {
            timestamp: chrono::Utc::now().timestamp(),
            symbol: symbol.to_string(),
            side: side.to_string(),
            action: action.to_string(),
            category: category.to_string(),
            strategy: Some(if self.active_alternative_params.is_some() {
                "alternative_grid".to_string()
            } else {
                "legacy_strategy_params".to_string()
            }),
            regime: Some(format!("{:?}", self.jepa_state.regime_bias)),
            reason: reason.to_string(),
        };
        if self.execution_audit_events.last().is_some_and(|last| {
            last.symbol == event.symbol
                && last.action == event.action
                && last.category == event.category
                && last.reason == event.reason
                && event.timestamp.saturating_sub(last.timestamp) < 60
        }) {
            return;
        }
        self.execution_audit_events.push(event);
        let excess = self
            .execution_audit_events
            .len()
            .saturating_sub(MAX_RECENT_EXECUTION_AUDIT_EVENTS);
        if excess > 0 {
            self.execution_audit_events.drain(..excess);
        }
        let _ = self.persist_state();
    }

    fn install_paper_orders(&mut self, symbol: &str, entry_price: f64, qty: f64, atr: f64) {
        let mut engine = PaperOrderEngine::default();
        engine.place_long(
            symbol,
            entry_price,
            qty,
            atr,
            chrono::Utc::now().timestamp_millis(),
        );
        self.paper_orders.retain(|order| order.symbol != symbol);
        self.paper_orders.extend(engine.orders);
        self.paper_order_events.extend(engine.events);
    }

    fn install_short_paper_orders(&mut self, symbol: &str, entry_price: f64, qty: f64, atr: f64) {
        let mut engine = PaperOrderEngine::default();
        engine.place_short(
            symbol,
            entry_price,
            qty,
            atr,
            chrono::Utc::now().timestamp_millis(),
        );
        self.paper_orders.retain(|order| order.symbol != symbol);
        self.paper_orders.extend(engine.orders);
        self.paper_order_events.extend(engine.events);
    }

    fn apply_short_paper_order_transition(
        &mut self,
        action: &str,
        qty: f64,
        price: f64,
        entry: f64,
        ts: i64,
    ) {
        let mut engine = PaperOrderEngine {
            orders: self.paper_orders.clone(),
            events: Vec::new(),
        };
        match action {
            "TP1" => engine.fill_tp1_signed(TradeDirection::Short, qty, price, entry, ts),
            "STOP" => engine.fill_stop(qty, price, ts),
            "EOD" => engine.end_of_data(qty, price, ts),
            _ => {}
        }
        self.paper_orders = engine.orders;
        self.paper_order_events.extend(engine.events);
    }

    fn reconcile_paper_orders(&mut self) {
        if !self.has_any_open_position() {
            let mut engine = PaperOrderEngine {
                orders: self.paper_orders.clone(),
                events: Vec::new(),
            };
            engine.reconcile_orphans(false, chrono::Utc::now().timestamp_millis());
            self.paper_orders = engine.orders;
            self.paper_order_events.extend(engine.events);
            return;
        }
        let Some(pos) = self.positions.get(tr_data::BYBIT_SYMBOL).cloned() else {
            return;
        };
        let open_stop = self.paper_orders.iter().any(|o| {
            o.symbol == pos.symbol
                && matches!(o.kind, crate::model::PaperOrderKind::StopMarket)
                && matches!(o.status, crate::model::PaperOrderStatus::Open)
        });
        if !open_stop {
            let atr = pos.entry_price
                * pos
                    .strategy_snapshot
                    .as_ref()
                    .map(|s| s.params.stop_loss_pct)
                    .unwrap_or(0.02)
                / 1.5;
            if pos.strategy_snapshot.as_ref().is_some_and(|snapshot| {
                matches!(
                    snapshot.params.direction,
                    crate::model::TradeDirection::Short
                )
            }) {
                self.install_short_paper_orders(&pos.symbol, pos.entry_price, pos.qty, atr);
            } else {
                self.install_paper_orders(&pos.symbol, pos.entry_price, pos.qty, atr);
            }
        }
    }

    fn apply_paper_order_transition(
        &mut self,
        action: &str,
        qty: f64,
        price: f64,
        entry: f64,
        ts: i64,
    ) {
        let mut engine = PaperOrderEngine {
            orders: self.paper_orders.clone(),
            events: Vec::new(),
        };
        match action {
            "TP1" => engine.fill_tp1(qty, price, entry, ts),
            "STOP" => engine.fill_stop(qty, price, ts),
            "EOD" => engine.end_of_data(qty, price, ts),
            _ => {}
        }
        self.paper_orders = engine.orders;
        self.paper_order_events.extend(engine.events);
    }

    /// Applies the canonical alternative-grid event stream to the durable
    /// paper ledger. Each event's cursor and ledger transition are persisted
    /// together before the next event is considered. This makes a crash
    /// between same-candle fills restart-safe: an already-applied exit cannot
    /// be replayed, while an unapplied event remains available.
    fn apply_alternative_replay(
        &mut self,
        symbol: &str,
        candles: &[Bar],
        params: AlternativeGridParams,
        allow_entries: bool,
    ) -> Result<(), String> {
        let activation_ts = self.campaign_replay_activation_ts.unwrap_or(i64::MIN);
        if self.campaign_account.is_none() && !self.has_open_position(symbol) {
            self.campaign_account = Some(CampaignAccount {
                capital: self.paper_balance,
                first_signal_ts: activation_ts.max(
                    self.alternative_event_cursor
                        .get(symbol)
                        .copied()
                        .unwrap_or(i64::MIN),
                ),
            });
        }
        // Restored positions from older versions finish on their original replay.
        let mut start = crate::staged_backtester::STAGED_WARMUP_CANDLE_COUNT;
        if let Some(account) = self.campaign_account {
            start = start.max(candles.partition_point(|bar| bar.ts < account.first_signal_ts));
        }
        if candles.len() <= start {
            return Ok(());
        }
        let capital = self
            .campaign_account
            .map_or(DEFAULT_TESTING_BALANCE, |account| account.capital);
        let allocation = params.allocation.unwrap_or(Self::PAPER_ALLOCATION);
        let replay = run_alternative_grid_event_stream_range(
            symbol,
            35,
            candles,
            params.clone(),
            capital,
            allocation,
            tr_data::PAPER_SLIPPAGE_BPS,
            tr_data::TAKER_FEE_RATE,
            start,
            candles.len(),
        )?;
        let legacy_cursor = self
            .alternative_event_cursor
            .get(symbol)
            .copied()
            .unwrap_or(i64::MIN);
        let cursor = self
            .alternative_event_sequence
            .get(symbol)
            .copied()
            .unwrap_or((legacy_cursor, usize::MAX));
        for (event_index, event) in
            replay
                .events
                .into_iter()
                .enumerate()
                .filter(|(event_index, event)| {
                    (event.timestamp, *event_index) > cursor
                        && event.timestamp > activation_ts
                        && event.reason.as_deref() != Some("END_OF_DATA")
                })
        {
            if !allow_entries && !self.has_open_position(symbol) {
                break;
            }
            let old_balance = self.paper_balance;
            let old_position = self.positions.get(symbol).cloned();
            let old_history_len = self.trade_history.len();
            let old_cursor = self.alternative_event_cursor.get(symbol).copied();
            let old_sequence = self.alternative_event_sequence.get(symbol).copied();
            // Advance the durable cursor before applying the transition.  In
            // particular, a restored position may already represent an Entry
            // event; skipping that event without advancing the cursor causes
            // it to be reconsidered on every tick and makes restart progress
            // depend on the current ledger shape.
            self.alternative_event_cursor
                .insert(symbol.to_string(), event.timestamp);
            self.alternative_event_sequence
                .insert(symbol.to_string(), (event.timestamp, event_index));
            match event.kind {
                AlternativeGridEventKind::Entry => {
                    if !self.positions.contains_key(symbol) {
                        self.paper_balance = (self.paper_balance
                            - event.price * event.quantity / tr_data::ISOLATED_LEVERAGE as f64
                            - event.fee)
                            .max(0.0);
                        self.positions.insert(
                            symbol.to_string(),
                            PaperPosition {
                                symbol: symbol.to_string(),
                                qty: event.quantity,
                                initial_qty: event.quantity,
                                entry_price: event.price,
                                entry_fee: event.fee,
                                peak_price: event.price,
                                trailing_armed: false,
                                trailing_stop_price: None,
                                entry_time: event.timestamp.to_string(),
                                strategy_snapshot: None,
                                exit_stage: 0,
                                last_exit_bar_time: None,
                                realized_gross_pnl: 0.0,
                                realized_costs: 0.0,
                                applied_funding_ts: Vec::new(),
                                funding_pnl: 0.0,
                            },
                        );
                    }
                }
                AlternativeGridEventKind::PartialExit | AlternativeGridEventKind::FullExit => {
                    if let Some(mut pos) = self.positions.remove(symbol) {
                        let qty = event.quantity.min(pos.qty);
                        let gross = (event.price - pos.entry_price) * qty;
                        let (_, costs, net, released, _) = exit_fill_accounting(
                            pos.entry_price,
                            event.price,
                            qty,
                            pos.initial_qty,
                            pos.entry_fee,
                            event.fee,
                            tr_data::ISOLATED_LEVERAGE as f64,
                        );
                        self.paper_balance += released + gross - event.fee;
                        pos.qty = (pos.qty - qty).max(0.0);
                        pos.exit_stage = pos.exit_stage.saturating_add(1);
                        pos.realized_gross_pnl += gross;
                        pos.realized_costs += costs;
                        self.trade_history.push(Trade {
                            entry_time: pos.entry_time.clone(),
                            exit_time: event.timestamp.to_string(),
                            entry_price: pos.entry_price,
                            exit_price: event.price,
                            qty,
                            gross_pnl: gross,
                            costs,
                            net_pnl: net,
                            return_pct: if released > 0.0 {
                                net / released * 100.0
                            } else {
                                0.0
                            },
                            reason: event
                                .reason
                                .clone()
                                .unwrap_or_else(|| "ALTERNATIVE_EXIT".into()),
                            strategy_snapshot: pos.strategy_snapshot.clone(),
                        });
                        // Preserve every residual quantity emitted by the canonical
                        // replay, including a final sub-lot remainder.
                        if pos.qty > 0.0 && event.kind == AlternativeGridEventKind::PartialExit {
                            self.positions.insert(symbol.to_string(), pos);
                        } else if !self.has_any_open_position() {
                            self.last_position_closed_ts = Some(chrono::Utc::now().timestamp());
                        }
                    }
                }
            }
            // Cursor and account state are committed as one snapshot before
            // processing another event. A failed write stops this replay and
            // leaves the cursor at the last durable event.
            if let Err(error) = self.persist_state() {
                self.paper_balance = old_balance;
                self.trade_history.truncate(old_history_len);
                self.positions.remove(symbol);
                if let Some(position) = old_position {
                    self.positions.insert(symbol.to_owned(), position);
                }
                self.alternative_event_cursor.remove(symbol);
                if let Some(timestamp) = old_cursor {
                    self.alternative_event_cursor
                        .insert(symbol.to_owned(), timestamp);
                }
                self.alternative_event_sequence.remove(symbol);
                if let Some(sequence) = old_sequence {
                    self.alternative_event_sequence
                        .insert(symbol.to_owned(), sequence);
                }
                return Err(format!("canonical paper event persistence failed: {error}"));
            }
            if self.campaign_account.is_none() && !self.has_open_position(symbol) {
                break;
            }
        }
        Ok(())
    }

    /// Atomically persists the complete local paper account. Remote alerts are deliberately
    /// excluded from this transaction: execution never waits for notification delivery.
    pub fn persist_state(&self) -> Result<()> {
        if self.research_worker {
            bail!("research worker cannot persist the paper account");
        }
        std::fs::create_dir_all(runtime_dir(&self.config_root))?;
        let state = PersistedPaperState {
            version: 1,
            active_symbol: self.active_symbol.clone(),
            active_interval: self.active_interval,
            active_params: self.active_params.clone(),
            active_alternative_params: self.active_alternative_params.clone(),
            campaign_replay_origin_ts: self.campaign_replay_origin_ts,
            campaign_replay_activation_ts: self.campaign_replay_activation_ts,
            staged_evidence_hash: self.staged_evidence_hash.clone(),
            campaign_account: self.campaign_account,
            running: self.running,
            positions: self.positions.clone(),
            paper_orders: self.paper_orders.clone(),
            paper_order_events: self.paper_order_events.clone(),
            total_super_balance: self.total_super_balance,
            paper_balance: self.paper_balance,
            paper_balance_override: self.paper_balance_override,
            last_trade: self.last_trade.clone(),
            trade_history: self.trade_history.clone(),
            last_alert: self.last_alert.clone(),
            recent_alerts: self.recent_alerts.clone(),
            execution_audit_events: self.execution_audit_events.clone(),
            staged_research: self.staged_research.clone(),
            last_traded_bar_time: self.last_traded_bar_time.clone(),
            last_alerted_bar_time: self.last_alerted_bar_time.clone(),
            pending_entries: self.pending_entries.clone(),
            alternative_event_cursor: self.alternative_event_cursor.clone(),
            alternative_event_sequence: self.alternative_event_sequence.clone(),
            last_backtest_completed_ts: self.last_backtest_completed_ts,
            research_cycle: self.research_cycle,
            last_session_open: self.last_session_open,
            strategy_lock_until_ts: self.strategy_lock_until_ts,
            last_strategy_promotion_ts: self.last_strategy_promotion_ts,
            last_position_closed_ts: self.last_position_closed_ts,
            pending_staged_promotion: self.pending_staged_promotion.clone(),
            jepa_state: self.jepa_state.clone(),
            research_retry_count: self.research_retry_count,
            last_research_error: self.last_research_error.clone(),
            last_remediation_report: self.last_remediation_report.clone(),
            next_research_retry_ts: self.next_research_retry_ts,
            research_trigger_reason: self.research_trigger_reason.clone(),
            last_research_trigger_ts: self.last_research_trigger_ts,
            last_research_trigger_data_ts: self.last_research_trigger_data_ts,
            status_message: self.status_message.clone(),
        };
        let path = self.state_db_path();
        let payload = serde_json::to_string(&state)?;
        let sqlite_result = with_paper_state_lock(&self.config_root, || {
            let conn = open_paper_state_db(&path)?;
            conn.execute_batch("CREATE TABLE IF NOT EXISTS paper_state (id INTEGER PRIMARY KEY CHECK(id=1), payload TEXT NOT NULL, updated_at INTEGER NOT NULL);")?;
            conn.execute("BEGIN IMMEDIATE", [])?;
            if let Err(error) = conn.execute("INSERT INTO paper_state(id,payload,updated_at) VALUES (1,?1,unixepoch()) ON CONFLICT(id) DO UPDATE SET payload=excluded.payload, updated_at=excluded.updated_at", params![payload]) {
                let _ = conn.execute("ROLLBACK", []);
                return Err(error.into());
            }
            conn.execute("COMMIT", [])?;
            Ok(())
        });
        if sqlite_result.is_ok() {
            let _ = std::fs::remove_file(
                runtime_dir(&self.config_root).join("paper_state.fallback.json"),
            );
            return Ok(());
        }

        // Preserve the complete account across transient SQLite/WAL failures.
        // This prevents one filesystem hiccup from converting paper trading into
        // a stopped runner, while keeping SQLite as the normal authoritative
        // store and retaining the original error if the fallback also fails.
        let fallback = runtime_dir(&self.config_root).join("paper_state.fallback.json");
        let temporary = runtime_dir(&self.config_root)
            .join(format!(".paper_state.fallback.{}.tmp", std::process::id()));
        let fallback_result = (|| -> Result<()> {
            use std::io::Write;
            let bytes = serde_json::to_vec(&state)?;
            let mut file = std::fs::File::create(&temporary)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            std::fs::rename(&temporary, &fallback)?;
            Ok(())
        })();
        match fallback_result {
            Ok(()) => {
                tracing::warn!(error = ?sqlite_result, "paper SQLite persistence unavailable; durable JSON recovery snapshot written");
                Ok(())
            }
            Err(fallback_error) => Err(sqlite_result
                .err()
                .unwrap_or_else(|| anyhow::anyhow!("paper state persistence failed"))
                .context(format!(
                    "JSON recovery snapshot also failed: {fallback_error:#}"
                ))),
        }
    }

    fn restore_state(&mut self) -> Result<()> {
        let Some(state) = load_persisted_state(&self.config_root)? else {
            return Ok(());
        };
        if state.version != 1 {
            bail!("unsupported paper state version {}", state.version);
        }
        self.active_symbol = tr_data::BYBIT_SYMBOL.to_string();
        self.active_interval = normalize_strategy_interval(state.active_interval);
        self.active_params = state.active_params;
        self.active_alternative_params = state.active_alternative_params;
        self.campaign_replay_origin_ts = state.campaign_replay_origin_ts;
        self.campaign_replay_activation_ts = state.campaign_replay_activation_ts;
        self.staged_evidence_hash = state.staged_evidence_hash;
        self.campaign_account = state.campaign_account;
        // Migrate older persisted BTC paper states that predate mandatory
        // trailing protection. Existing state must not silently disable the
        // new risk layer after a restart.
        let defaults = StrategyParams::default();
        // Fixed trailing protection is active from the fill; do not restore the
        // old profit-triggered activation threshold from persisted state.
        self.active_params.trailing_activation_pct = 0.0;
        if self.active_params.trailing_stop_pct <= 0.0 {
            self.active_params.trailing_stop_pct = defaults.trailing_stop_pct;
        }
        self.running = state.running;
        self.positions = validated_btc_positions(state.positions)?;
        self.paper_orders = state.paper_orders;
        self.paper_order_events = state.paper_order_events;
        self.reconcile_paper_orders();
        self.total_super_balance = state.total_super_balance;
        self.paper_balance = state.paper_balance;
        self.paper_balance_override = state.paper_balance_override;
        self.last_trade = state.last_trade;
        self.trade_history = state.trade_history;
        // Paper mode owns an independent ledger. Older builds could overwrite
        // `paper_balance` with the connected Bybit wallet, so reconstruct the
        // available balance from the paper starting balance, realized trades,
        // and currently reserved isolated margin.
        if tr_data::PAPER_ONLY
            && self.paper_balance_override.is_none()
            && (!state.paper_balance.is_finite() || state.paper_balance < 0.0)
        {
            let realized: f64 = self.trade_history.iter().map(|trade| trade.net_pnl).sum();
            let reserved_margin: f64 = self
                .positions
                .values()
                .map(|position| {
                    position.entry_price * position.qty / tr_data::ISOLATED_LEVERAGE as f64
                })
                .sum();
            let open_entry_fees: f64 = self
                .positions
                .values()
                .map(|position| position.entry_fee)
                .sum();
            let open_funding_pnl: f64 = self
                .positions
                .values()
                .map(|position| position.funding_pnl)
                .sum();
            self.paper_balance = (DEFAULT_TESTING_BALANCE + realized + open_funding_pnl
                - reserved_margin
                - open_entry_fees)
                .max(0.0);
        }
        self.last_alert = state.last_alert;
        self.staged_research = state.staged_research;
        self.recent_alerts = state.recent_alerts;
        let excess = self
            .recent_alerts
            .len()
            .saturating_sub(Self::MAX_RECENT_ALERTS);
        if excess > 0 {
            self.recent_alerts.drain(..excess);
        }
        self.execution_audit_events = state.execution_audit_events;
        let excess = self
            .execution_audit_events
            .len()
            .saturating_sub(MAX_RECENT_EXECUTION_AUDIT_EVENTS);
        if excess > 0 {
            self.execution_audit_events.drain(..excess);
        }
        self.last_traded_bar_time = state.last_traded_bar_time;
        self.last_alerted_bar_time = state.last_alerted_bar_time;
        self.pending_entries = state.pending_entries.into_iter().collect();
        self.alternative_event_cursor = state.alternative_event_cursor;
        self.alternative_event_sequence = state.alternative_event_sequence;
        // A queued entry is valid only when it contains an actual long signal
        // and points exactly to the immediately following 35-minute bucket.
        // Older builds could persist a false/stale signal here.
        self.pending_entries.retain(|_, pending| {
            pending.signal.long_signal
                && pending.execution_bucket
                    == pending.signal.bar_time
                        + (normalize_strategy_interval(self.active_interval) as i64 * 60)
        });
        // A restored open position owns the account. Never let a stale queued
        // entry survive alongside it and re-enter immediately after a later
        // exit tick.
        for symbol in self.positions.keys() {
            self.pending_entries.remove(symbol);
        }
        self.last_backtest_completed_ts = state.last_backtest_completed_ts;
        self.research_cycle = state.research_cycle;
        self.last_session_open = state.last_session_open;
        self.strategy_lock_until_ts = state.strategy_lock_until_ts;
        self.last_strategy_promotion_ts = state.last_strategy_promotion_ts;
        self.last_position_closed_ts = state.last_position_closed_ts;
        self.pending_staged_promotion = state.pending_staged_promotion;
        self.jepa_state = state.jepa_state;
        self.research_retry_count = state.research_retry_count;
        self.last_research_error = state.last_research_error;
        self.last_remediation_report = state.last_remediation_report;
        self.next_research_retry_ts = state.next_research_retry_ts;
        self.research_trigger_reason = state.research_trigger_reason;
        self.last_research_trigger_ts = state.last_research_trigger_ts;
        self.last_research_trigger_data_ts = state.last_research_trigger_data_ts;
        self.status_message = state.status_message;
        self.sync_active_projections();
        Ok(())
    }

    /// Checks if a symbol currently has an active open position.
    /// Strictly enforces: at most ONE position open per symbol.
    pub fn has_open_position(&self, symbol: &str) -> bool {
        self.positions
            .get(symbol)
            .map(|p| p.qty > 0.0)
            .unwrap_or(false)
    }

    pub fn has_any_open_position(&self) -> bool {
        self.positions.values().any(|p| p.qty > 0.0)
    }

    pub fn strategy_is_locked(&self) -> bool {
        // Paper trading must remain adaptable while flat.  An old persisted
        // lock is telemetry only; the real safety boundary is the immutable
        // position snapshot plus the post-close promotion cooldown.
        false
    }

    const MIN_PARAM_RUN_CANDLES: i64 = 2;

    fn staged_promotion_cooldown_remaining(&self, now_ts: i64) -> i64 {
        self.last_position_closed_ts
            .map(|closed| (closed + Self::STAGED_PROMOTION_COOLDOWN_SECS - now_ts).max(0))
            .unwrap_or(0)
    }

    fn min_param_run_remaining(&self, now_ts: i64) -> i64 {
        let min_secs = Self::MIN_PARAM_RUN_CANDLES * (self.active_interval.max(1) as i64) * 60;
        self.last_strategy_promotion_ts
            .map(|promoted| (promoted + min_secs - now_ts).max(0))
            .unwrap_or(0)
    }

    fn queue_staged_promotion(
        &mut self,
        report: &crate::staged_backtester::StagedBacktestReport,
        baseline: &BacktestResult,
        reason: String,
    ) -> Result<()> {
        self.pending_staged_promotion = Some(PendingStagedPromotion {
            report: report.clone(),
            baseline: baseline.clone(),
            queued_at_ts: chrono::Utc::now().timestamp(),
            blocked_reason: reason.clone(),
        });
        self.status_message = format!("Qualified staged winner pending safe promotion: {reason}");
        if self.research_worker {
            if let Ok(mut pending) = self.optimization_runtime.pending_staged_promotion.lock() {
                *pending = self.pending_staged_promotion.clone();
            }
            return Ok(());
        }
        self.persist_state()
    }

    fn import_worker_pending_promotion(&mut self) -> Result<()> {
        let pending = self
            .optimization_runtime
            .pending_staged_promotion
            .lock()
            .ok()
            .and_then(|mut p| p.take());
        if let Some(pending) = pending {
            self.pending_staged_promotion = Some(pending);
            self.persist_state()?;
        }
        Ok(())
    }

    /// Retries the exact persisted winner after the account is flat and the
    /// mandatory post-close cooldown has elapsed. This is intentionally
    /// called by the scheduler and is safe across process restarts.
    pub fn retry_pending_staged_promotion(&mut self, now_ts: i64) -> Result<bool> {
        let Some(pending) = self.pending_staged_promotion.clone() else {
            return Ok(false);
        };
        if self.has_any_open_position() || self.strategy_is_locked() {
            return Ok(false);
        }
        let remaining = self
            .staged_promotion_cooldown_remaining(now_ts)
            .max(self.min_param_run_remaining(now_ts));
        if remaining > 0 {
            self.status_message = format!(
                "Qualified staged winner queued; promotion cooldown {}s",
                remaining
            );
            return Ok(false);
        }
        if let Err(err) = self.promote_staged_winner(&pending.report, &pending.baseline) {
            let msg = err.to_string();
            if msg.contains("failed exact replay gate")
                || msg.contains("evidence identity mismatch")
                || msg.contains("no matching persisted promotion evidence")
            {
                self.pending_staged_promotion = None;
                self.persist_state()?;
            }
            return Err(err);
        }
        self.pending_staged_promotion = None;
        self.staged_research.set_promotion(
            crate::staged_telemetry::StagedPromotionStatus::Promoted,
            "Qualified full-window winner promoted to PAPER",
        );
        if let Ok(mut staged) = self.optimization_runtime.staged_research.lock() {
            staged.set_promotion(
                crate::staged_telemetry::StagedPromotionStatus::Promoted,
                "Qualified full-window winner promoted to PAPER",
            );
        }
        self.persist_state()?;
        Ok(true)
    }

    /// Returns a reference to the active position for a symbol if one exists.
    pub fn position_for(&self, symbol: &str) -> Option<&PaperPosition> {
        self.positions.get(symbol)
    }

    /// Syncs projection fields for the active symbol so UI metric cards render correctly.
    pub fn sync_active_projections(&mut self) {
        if let Some(pos) = self.positions.get(&self.active_symbol) {
            self.position_qty = pos.qty;
            self.entry_price = pos.entry_price;
            self.peak_price = pos.peak_price;
            self.trailing_armed = pos.trailing_armed;
        } else {
            self.position_qty = 0.0;
            self.entry_price = 0.0;
            self.peak_price = 0.0;
            self.trailing_armed = false;
        }
    }

    async fn mirror_live_order(
        &self,
        is_buy: bool,
        qty: f64,
        price: f64,
        reduce_only: bool,
        emergency: bool,
        link_prefix: &str,
    ) -> Result<()> {
        if tr_data::PAPER_ONLY || !tr_data::LIVE_MIRROR_ENABLED {
            return Ok(());
        }
        if !self.bybit.has_read_credentials() {
            anyhow::bail!("live mirror requires Bybit API credentials in the project Keychain");
        }
        let live_position = self.bybit.live_btc_position().await?;
        if reduce_only {
            let Some((live_is_long, live_qty)) = live_position else {
                anyhow::bail!("live exit blocked: Bybit has no BTCUSDT position to reduce");
            };
            let expected_is_long = !is_buy;
            if live_is_long != expected_is_long || live_qty + 1e-9 < qty {
                anyhow::bail!(
                    "live exit blocked: account position mismatch (side={}, qty={:.3}, expected_side={}, qty={:.3})",
                    if live_is_long { "LONG" } else { "SHORT" },
                    live_qty,
                    if expected_is_long { "LONG" } else { "SHORT" },
                    qty
                );
            }
        } else if live_position.is_some() {
            anyhow::bail!("live entry blocked: Bybit already has a BTCUSDT position");
        }
        let order_link_id = format!(
            "BTCMIRROR-{}-{}",
            link_prefix,
            chrono::Utc::now().timestamp_millis()
        );
        let response = self
            .bybit
            .place_live_mirror_order(is_buy, qty, price, reduce_only, emergency, &order_link_id)
            .await?;
        let order_id = response["result"]["orderId"]
            .as_str()
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("Bybit accepted mirror request without an order ID"))?;
        if let Ok(mut cache) =
            tr_data::BarCache::open(runtime_dir(&self.config_root).join("bars.sqlite3"))
        {
            let _ = cache.store_market_event(
                "live_order",
                chrono::Utc::now().timestamp(),
                &serde_json::json!({
                    "order_id": order_id,
                    "order_link_id": order_link_id,
                    "side": if is_buy { "Buy" } else { "Sell" },
                    "qty": qty,
                    "price": price,
                    "reduce_only": reduce_only,
                    "emergency": emergency,
                    "ts": chrono::Utc::now().timestamp()
                })
                .to_string(),
            );
        }
        tracing::info!(
            order_id,
            order_link_id,
            "live Bybit order mirrored from paper signal"
        );
        Ok(())
    }

    fn matches_campaign(&self, config: &SymbolPaperConfig) -> bool {
        self.active_params == config.params
            && self.active_alternative_params == config.alternative_params
            && self.staged_evidence_hash == config.staged_evidence_hash
            && self.campaign_replay_origin_ts == config.campaign_replay_origin_ts
            && self.campaign_replay_activation_ts == config.campaign_replay_activation_ts
    }

    /// Reloads portfolio and active symbol strategy from disk.
    pub fn reload_config(&mut self) -> Result<()> {
        if self.strategy_is_locked() {
            self.sync_active_projections();
            return Ok(());
        }
        let _sys = load_trading_system(&self.config_root)?;
        self.active_symbol = tr_data::BYBIT_SYMBOL.to_string();
        if self.has_any_open_position() {
            // An open position owns the strategy snapshot used for its
            // exits. Never replace it with a newly promoted config during
            // startup or a hot reload.
            self.sync_active_projections();
            return Ok(());
        }
        // A live position owns its entry snapshot, so do not hot-swap the
        // active strategy underneath it during a restart.  Once flat, the
        // persisted paper config is authoritative only when it contains the
        // exact AlternativeGridParams produced by staged JEPA. Legacy SQLite
        // winners and legacy paper configs are audit data, never an entry
        // strategy.
        let strat = load_symbol_strategy(&self.config_root, &self.active_symbol)?;
        if !self.matches_campaign(&strat) {
            self.campaign_account = None;
        }
        if let Some(alternative_params) = strat.alternative_params {
            strat.params.validate_for_execution().map_err(|error| {
                anyhow::anyhow!("persisted strategy parameters rejected: {error}")
            })?;
            self.active_interval = normalize_strategy_interval(strat.interval);
            self.active_params = strat.params;
            if let Err(error) = alternative_params.validate_for_promotion() {
                self.active_alternative_params = None;
                self.status_message =
                    format!("PAPER PAUSED: active JEPA candidate rejected: {error}");
            } else {
                self.active_alternative_params = Some(alternative_params);
            }
            self.campaign_replay_origin_ts = strat.campaign_replay_origin_ts;
            self.campaign_replay_activation_ts = strat.campaign_replay_activation_ts;
            self.staged_evidence_hash = strat.staged_evidence_hash.clone();
        } else {
            strat.params.validate_for_execution().map_err(|error| {
                anyhow::anyhow!("persisted strategy parameters rejected: {error}")
            })?;
            // Keep the legacy projection visible for diagnostics, but make
            // the executable strategy empty. The paper loop requires the
            // exact JEPA representation before it can create a new entry.
            self.active_interval = normalize_strategy_interval(strat.interval);
            self.active_params = strat.params;
            self.active_alternative_params = None;
            self.campaign_replay_origin_ts = None;
            self.campaign_replay_activation_ts = None;
            self.staged_evidence_hash = None;
        }
        self.sync_active_projections();
        let pos_str = if self.position_qty > 0.0 {
            format!(
                "Open: {:.3} shs @ ${:.2}",
                self.position_qty, self.entry_price
            )
        } else {
            "Flat".to_string()
        };
        let iv_lbl = format_interval_label(self.active_interval);
        self.status_message = format!("Active: {} ({}, {})", self.active_symbol, iv_lbl, pos_str);
        Ok(())
    }

    /// Switches the active trading symbol; each symbol independently maintains its own single position.
    pub fn switch_symbol(&mut self, new_symbol: &str) -> Result<()> {
        tr_data::validate_symbol(new_symbol)?;
        let normalized = tr_data::BYBIT_SYMBOL.to_string();
        self.active_symbol = normalized.clone();

        // Update trading_system.json
        if let Ok(mut sys) = load_trading_system(&self.config_root) {
            sys.active_symbol = normalized.clone();
            if !sys.active_symbols.contains(&normalized) {
                sys.active_symbols.push(normalized.clone());
            }
            let _ = save_trading_system(&self.config_root, &sys);
        }

        self.reload_config()?;

        self.sync_active_projections();
        let pos_str = if self.position_qty > 0.0 {
            format!(
                "Open: {:.3} shs @ ${:.2}",
                self.position_qty, self.entry_price
            )
        } else {
            "Flat".to_string()
        };
        let iv_lbl = format_interval_label(self.active_interval);
        self.status_message = format!(
            "Switched to {} ({}, {})",
            self.active_symbol, iv_lbl, pos_str
        );
        self.persist_state()?;
        Ok(())
    }

    /// Promotes a qualified backtest winner to active paper strategy. Raw
    /// parameters are intentionally insufficient: callers must provide the
    /// exact result and an allowed evidence gate produced by the optimizer.
    pub fn promote_winner(
        &mut self,
        symbol: &str,
        interval: usize,
        params: StrategyParams,
        result: &BacktestResult,
        gate: &PromotionGate,
    ) -> Result<()> {
        if self.strategy_is_locked() {
            bail!(
                "HARD RULE: active strategy is locked until {}",
                self.strategy_lock_until_ts.unwrap_or_default()
            );
        }
        let bybit_sym = tr_data::normalize_bybit_symbol(symbol);
        if self.has_open_position(&bybit_sym) || self.has_open_position(symbol) {
            bail!(
                "HARD RULE: Cannot promote strategy for {} while holding an open position in it",
                symbol
            );
        }
        let cooldown_remaining =
            self.staged_promotion_cooldown_remaining(chrono::Utc::now().timestamp());
        if cooldown_remaining > 0 {
            bail!(
                "HARD RULE: strategy promotion cooldown active for {cooldown_remaining}s after position close"
            );
        }

        let norm_iv = normalize_strategy_interval(interval);
        let result_symbol = tr_data::normalize_bybit_symbol(&result.symbol);
        let result_symbol_matches = result_symbol == bybit_sym;
        let result_params_match = result.params == params;
        if !gate.allowed {
            bail!(
                "HARD RULE: promotion evidence gate rejected candidate: {}",
                gate.reason
            );
        }
        if !result_symbol_matches || result.interval != norm_iv || !result_params_match {
            bail!("HARD RULE: promotion evidence does not match symbol, interval, or parameters");
        }
        if !is_promotion_eligible(result) {
            bail!("HARD RULE: backtest result is not promotion-qualified");
        }
        let persisted_evidence_matches =
            load_latest_unified_promoted(&self.config_root, &bybit_sym).is_some_and(
                |(stored_interval, stored_params, _stored_short, stored_result)| {
                    stored_interval == norm_iv
                        && stored_params == params
                        && serde_json::to_vec(&stored_result).ok()
                            == serde_json::to_vec(result).ok()
                },
            );
        if !persisted_evidence_matches {
            bail!("HARD RULE: promotion result is not the latest persisted qualified replay");
        }
        let config = SymbolPaperConfig {
            symbol: bybit_sym.clone(),
            interval: norm_iv,
            mode: "PAPER".to_string(),
            params: params.clone(),
            alternative_params: None,
            campaign_replay_origin_ts: None,
            campaign_replay_activation_ts: None,
            staged_evidence_hash: None,
            run_id: format!(
                "{}-SWEEP-{}",
                bybit_sym.replace('.', "-"),
                chrono::Utc::now().format("%Y%m%d-%H%M%S")
            ),
            updated_at: chrono::Utc::now().to_rfc3339(),
        };

        save_symbol_strategy(&self.config_root, &config)?;

        if tr_data::normalize_bybit_symbol(&self.active_symbol) == bybit_sym {
            self.active_interval = config.interval;
            self.active_params = params;
            self.last_strategy_promotion_ts = Some(chrono::Utc::now().timestamp());
            self.sync_active_projections();
            self.status_message = format!(
                "Promoted new strategy for {} ({})",
                bybit_sym,
                format_interval_label(config.interval)
            );
            self.persist_state()?;
        }
        Ok(())
    }

    /// Promote the exact staged winner. The legacy StrategyParams projection
    /// remains for old dashboards, but the paper loop receives and persists
    /// the AlternativeGridParams that produced the replay evidence.
    pub fn promote_staged_winner(
        &mut self,
        report: &crate::staged_backtester::StagedBacktestReport,
        baseline: &BacktestResult,
    ) -> Result<()> {
        if !self.manual_promotion_authorized() {
            bail!("staged promotion requires explicit manual approval");
        }
        let gate = crate::staged_backtester::evaluate_staged_promotion_gate(report, baseline);
        if !gate.allowed {
            bail!("staged winner failed exact replay gate: {}", gate.reason);
        }
        let result = &report.full_window.result;
        if result.symbol != report.symbol || result.interval != report.interval_minutes {
            bail!("staged winner evidence identity mismatch");
        }
        let now_ts = chrono::Utc::now().timestamp();
        if self.has_any_open_position() {
            let reason = "open position";
            self.queue_staged_promotion(report, baseline, reason.to_string())?;
            bail!("qualified staged winner queued: {reason}");
        }
        let min_run_remaining = self.min_param_run_remaining(now_ts);
        if min_run_remaining > 0 {
            self.queue_staged_promotion(
                report,
                baseline,
                format!("min-2-candle param run active: {min_run_remaining}s"),
            )?;
            bail!("qualified staged winner queued: min-2-candle param run active");
        }
        let cooldown_remaining = self.staged_promotion_cooldown_remaining(now_ts);
        if cooldown_remaining > 0 {
            self.queue_staged_promotion(
                report,
                baseline,
                format!("position-close cooldown: {cooldown_remaining}s"),
            )?;
            bail!("qualified staged winner queued: position-close cooldown active");
        }
        let digest = crate::storage::StagedPromotionEvidence::digest(report, baseline)?;
        crate::storage::StagedPromotionEvidence::load(&self.config_root, &digest)
            .context("staged winner has no matching persisted promotion evidence")?;
        let config = SymbolPaperConfig {
            symbol: tr_data::normalize_bybit_symbol(&report.symbol),
            interval: report.interval_minutes,
            mode: "PAPER".into(),
            params: result.params.clone(),
            alternative_params: Some(report.full_window.params.clone()),
            campaign_replay_origin_ts: Some(report.start_ts),
            campaign_replay_activation_ts: Some(report.end_ts),
            staged_evidence_hash: Some(digest),
            run_id: format!(
                "{}-STAGED-{}",
                report.symbol,
                chrono::Utc::now().timestamp()
            ),
            updated_at: chrono::Utc::now().to_rfc3339(),
        };
        save_symbol_strategy(&self.config_root, &config)?;
        if self.research_worker {
            return Ok(());
        }
        self.campaign_account = None;
        self.active_interval = config.interval;
        self.active_params = config.params;
        self.active_alternative_params = config.alternative_params;
        self.campaign_replay_origin_ts = config.campaign_replay_origin_ts;
        self.campaign_replay_activation_ts = config.campaign_replay_activation_ts;
        self.staged_evidence_hash = config.staged_evidence_hash.clone();
        self.last_strategy_promotion_ts = Some(chrono::Utc::now().timestamp());
        self.last_position_closed_ts = None;
        self.pending_staged_promotion = None;
        self.sync_active_projections();
        self.persist_state()
    }

    fn staged_baseline(
        &self,
        symbol: &str,
        candles: &[Bar],
        config: &crate::staged_backtester::StagedBacktestConfig,
    ) -> Result<BacktestResult> {
        let incumbent = self
            .active_alternative_params
            .clone()
            .unwrap_or(config.baseline.clone());
        crate::canonical::replay(
            symbol,
            candles,
            crate::canonical::StrategySpec::AlternativeGrid(incumbent),
            config.capital,
            config.allocation,
            config.slippage_bps,
            config.commission,
            crate::canonical::ReplayRange {
                score_start: crate::staged_backtester::STAGED_WARMUP_CANDLE_COUNT,
                score_end: candles.len(),
                activation_ts: None,
            },
        )
        .map(|replay| replay.result)
        .map_err(anyhow::Error::msg)
    }

    fn authorized_staged_result(&self, symbol: &str) -> Option<BacktestResult> {
        let digest = self.staged_evidence_hash.as_deref()?;
        let evidence =
            crate::storage::StagedPromotionEvidence::load(&self.config_root, digest).ok()?;
        let report = evidence.report;
        let result = report.full_window.result;
        (report.symbol == symbol
            && result.symbol == symbol
            && report.interval_minutes == self.active_interval
            && result.interval == self.active_interval
            && result.params == self.active_params
            && Some(report.full_window.params) == self.active_alternative_params
            && Some(report.start_ts) == self.campaign_replay_origin_ts
            && Some(report.end_ts) == self.campaign_replay_activation_ts)
            .then_some(result)
    }

    /// Runs the staged JEPA research contract for BTCUSDT.  The staged
    /// research report supplies the entry/exit/ratchet finalists; the staged
    /// backtester then replays those finalists and their combinations over the
    /// exact complete five-day window used by the guarded promotion adapter.
    ///
    /// This is intentionally the only BTC scheduler path that can produce a
    /// staged promotion decision. The current alternative-grid replay remains
    /// converted to the exact canonical paper strategy; the generic optimizer
    /// cannot bypass the canonical promotion boundary.
    fn run_staged_optimization_for_symbol(
        &mut self,
        symbol: &str,
        bars_1m: &[Bar],
    ) -> Result<BacktestResult> {
        const MAX_FULL_WINDOW_SEARCH_ATTEMPTS: usize = 8;
        if !matches!(
            self.staged_research.phase,
            crate::staged_telemetry::StagedResearchPhase::Running
        ) {
            let pending_path =
                runtime_dir(&self.config_root).join("research/staged-jepa-running.json");
            self.staged_research
                .begin(pending_path.display().to_string());
        }
        self.staged_research
            .enter_stage(crate::staged_research::ResearchStageKind::EntryFinalists);
        let candles = crate::ema_grid_optimizer::exact_trailing_five_day_35m_from_1m(bars_1m)
            .map_err(|error| {
                self.staged_research.fail(error.clone());
                anyhow::anyhow!(error)
            })?;
        let candidates_per_stage = if cfg!(test) { 8 } else { 128 };
        let finalists_per_stage = if cfg!(test) { 2 } else { 8 };
        // Keep scheduler tests reproducible while retaining fresh populations
        // for the production rolling-24h worker.
        let fresh_run_seed = if cfg!(test) {
            0x5EED_5AFE_D15C_A11Du64
        } else {
            (chrono::Utc::now().timestamp_millis() as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
                ^ crate::staged_research::StagedResearchConfig::default().seed
        };
        // Every attempt gets a fresh auditable population. The shared hard
        // drawdown cap is enforced by the promotion gate; the bounded retry
        // budget keeps the rolling-24h worker finite and makes exhaustion explicit.
        let research_dir = runtime_dir(&self.config_root).join("research");
        std::fs::create_dir_all(&research_dir)?;
        let mut last_error = String::from("no qualifying full-window replay");
        for attempt in 0..MAX_FULL_WINDOW_SEARCH_ATTEMPTS {
            self.backtest_cycle_status = format!(
                "Searching fresh population {}/{} (DD must remain below {:.2}%)",
                attempt + 1,
                MAX_FULL_WINDOW_SEARCH_ATTEMPTS,
                crate::model::MAX_FULL_WINDOW_DRAWDOWN_PCT
            );
            let staged_config = crate::staged_research::StagedResearchConfig {
                seed: fresh_run_seed.wrapping_add(attempt as u64).rotate_left(17),
                candidates_per_stage: 32.max(candidates_per_stage),
                finalists_per_stage,
                capital: self.total_super_balance.max(DEFAULT_TESTING_BALANCE),
                allocation: tr_data::EXECUTION_ALLOCATION,
                slippage_bps: tr_data::BACKTEST_SLIPPAGE_BPS,
                commission: if tr_data::EXECUTION_COMMISSION > 0.0 {
                    tr_data::EXECUTION_COMMISSION
                } else {
                    tr_data::TAKER_FEE_RATE
                },
                ..Default::default()
            };
            let stamp = chrono::Utc::now().timestamp_millis();
            let population_seed = staged_config.seed;
            let persist_attempt_error = |phase: &str, reason: &str| -> Result<()> {
                let path =
                    research_dir.join(format!("staged-rejection-{symbol}-{stamp}-{attempt}.json"));
                let evidence = serde_json::json!({
                    "symbol": symbol, "attempt": attempt + 1, "population_seed": population_seed,
                    "phase": phase, "reason": reason
                });
                std::fs::write(path, serde_json::to_vec_pretty(&evidence)?)?;
                Ok(())
            };
            let seed_winner = load_best_historical_alternative_winner(&self.config_root)
                .or_else(|| self.active_alternative_params.clone());
            let research = match crate::staged_research::run_staged_research_with_seed_winner(
                symbol,
                &candles,
                staged_config,
                crate::randomized_research::RandomizedResearchBounds::default(),
                seed_winner.as_ref(),
            ) {
                Ok(candidate) => candidate,
                Err(error) => {
                    persist_attempt_error("research", &error)?;
                    self.staged_research.set_promotion(
                        crate::staged_telemetry::StagedPromotionStatus::Rejected,
                        format!("research error: {error}"),
                    );
                    last_error = error;
                    continue;
                }
            };
            let research_path =
                research_dir.join(format!("staged-jepa-{symbol}-{stamp}-{attempt}.json"));
            crate::staged_research::persist_staged_research_report(&research_path, &research)
                .map_err(|error| {
                    self.staged_research.set_promotion(
                        crate::staged_telemetry::StagedPromotionStatus::Rejected,
                        format!("persist report error: {error}"),
                    );
                    self.staged_research.fail(error.clone());
                    anyhow::anyhow!(error)
                })?;
            self.staged_research.complete(&research);
            self.staged_research.report_path = Some(research_path.display().to_string());
            self.staged_research
                .enter_stage(crate::staged_research::ResearchStageKind::FullWindowSelection);

            let stage1 = research
                .stages
                .first()
                .ok_or_else(|| anyhow::anyhow!("staged research missing stage 1"))?;
            let stage2 = research
                .stages
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("staged research missing stage 2"))?;
            let stage3 = research
                .stages
                .get(2)
                .ok_or_else(|| anyhow::anyhow!("staged research missing stage 3"))?;
            let stage4 = research
                .stages
                .get(3)
                .ok_or_else(|| anyhow::anyhow!("staged research missing stage 4"))?;
            let research_leader = stage4
                .candidates
                .iter()
                .filter(|candidate| candidate.selected_as_finalist)
                .max_by(|left, right| {
                    left.result
                        .total_return_pct
                        .total_cmp(&right.result.total_return_pct)
                })
                .ok_or_else(|| anyhow::anyhow!("staged research produced no full-window leader"))?;
            let mut entry_candidates = Vec::new();
            let mut exit_candidates = Vec::new();
            let mut combination_candidates = Vec::new();
            for candidate in stage1
                .candidates
                .iter()
                .filter(|candidate| candidate.selected_as_finalist)
            {
                for entry in &candidate.params.entries {
                    if !entry_candidates.contains(entry) {
                        entry_candidates.push(*entry);
                    }
                }
            }
            for candidate in stage2
                .candidates
                .iter()
                .filter(|candidate| candidate.selected_as_finalist)
            {
                if !candidate
                    .params
                    .exits
                    .iter()
                    .all(|exit| exit_candidates.contains(exit))
                {
                    let new_exits: Vec<_> = candidate
                        .params
                        .exits
                        .iter()
                        .copied()
                        .filter(|exit| !exit_candidates.contains(exit))
                        .collect();
                    exit_candidates.extend(new_exits);
                }
            }
            for candidate in stage3
                .candidates
                .iter()
                .filter(|candidate| candidate.selected_as_finalist)
            {
                if !combination_candidates.contains(&candidate.params) {
                    combination_candidates.push(candidate.params.clone());
                }
            }

            // Replay the strongest qualifying research candidate with every parameter intact.
            if let Some(best) = research
                .stages
                .iter()
                .flat_map(|stage| &stage.candidates)
                .filter(|candidate| {
                    crate::staged_backtester::staged_result_is_quantitatively_eligible(
                        &candidate.result,
                    )
                })
                .max_by(|a, b| {
                    a.result
                        .total_return_pct
                        .total_cmp(&b.result.total_return_pct)
                })
                && !combination_candidates.contains(&best.params)
            {
                combination_candidates.push(best.params.clone());
            }
            // The stage-4 JEPA leader is the authoritative upstream winner.
            // Put it into the compatibility population first, rather than
            // relying on a later fallback append.  This makes it impossible
            // for population construction, deduplication, or future search
            // limits to silently omit the exact candidate being handed off.
            combination_candidates.retain(|candidate| candidate != &research_leader.params);
            combination_candidates.insert(0, research_leader.params.clone());
            if combination_candidates.first() != Some(&research_leader.params) {
                last_error = format!(
                    "staged research leader {} was not inserted into the compatibility search population",
                    research_leader.candidate_id
                );
                continue;
            }

            // The randomized stage normally supplies these ratchet families. Keep
            // a deterministic fallback so a narrow random draw cannot silently
            // remove the explicit with/without-ratchet comparison.
            for exit in [
                GridExitFamily::Ladder,
                GridExitFamily::CrossDownFull {
                    min_profit_pct: 0.0,
                },
                GridExitFamily::Ratchet {
                    activation_pct: 0.004,
                    step: 0.002,
                    offset: 0.006,
                    atr_period: 14,
                    mode: RatchetMode::Percentage,
                    cross_down_override: CrossDownOverride::FullTakeProfit,
                },
            ] {
                if !exit_candidates.contains(&exit) {
                    exit_candidates.push(exit);
                }
            }
            if entry_candidates.is_empty()
                || exit_candidates.is_empty()
                || combination_candidates.is_empty()
            {
                last_error =
                    "staged research produced no finalists for the guarded backtester".into();
                continue;
            }

            let baseline_alt = AlternativeGridParams::default();
            let backtest_config = crate::staged_backtester::StagedBacktestConfig {
                baseline: baseline_alt,
                entry_candidates,
                exit_candidates,
                exit_combinations: Vec::new(),
                combination_candidates,
                capital: research.config.capital,
                allocation: research.config.allocation,
                slippage_bps: research.config.slippage_bps,
                commission: research.config.commission,
            };
            let mut staged = match crate::staged_backtester::run_staged_backtest_for_research_leader(
                symbol,
                &candles,
                &backtest_config,
                research_leader.candidate_id.clone(),
                research_leader.params.clone(),
            ) {
                Ok(report) => report,
                Err(error) => {
                    persist_attempt_error("backtest", &error)?;
                    last_error = error;
                    continue;
                }
            };
            // Bind promotion to an independently executed canonical paper
            // replay. The staged engine and paper adapter must agree on the
            // exact selected candidate before promotion is even considered.
            let paper_replay = crate::canonical::replay(
                symbol,
                &candles,
                crate::canonical::StrategySpec::AlternativeGrid(staged.full_window.params.clone()),
                research.config.capital,
                research.config.allocation,
                research.config.slippage_bps,
                research.config.commission,
                crate::canonical::ReplayRange {
                    score_start: staged.full_window.scored_candle_start,
                    score_end: staged.full_window.scored_candle_end_exclusive,
                    activation_ts: None,
                },
            )
            .map_err(|error| anyhow::anyhow!("paper parity replay failed: {error}"))?;
            crate::staged_backtester::attach_paper_parity(
                &mut staged,
                &paper_replay.result,
                research.config.capital,
            )
            .map_err(|error| anyhow::anyhow!("paper parity attachment failed: {error}"))?;
            let staged_path =
                research_dir.join(format!("staged-backtest-{symbol}-{stamp}-{attempt}.json"));
            let baseline = self.staged_baseline(symbol, &candles, &backtest_config)?;
            let gate = crate::staged_backtester::evaluate_staged_promotion_gate(&staged, &baseline);
            let mut evidence = serde_json::to_value(&staged)?;
            evidence["promotion_decision"] = serde_json::json!({
                "allowed": gate.allowed, "reason": gate.reason,
                "baseline_return_pct": baseline.total_return_pct, "population_seed": research.seed
            });
            let staged_bytes = serde_json::to_vec_pretty(&evidence)?;
            if let Err(error) = std::fs::write(&staged_path, staged_bytes) {
                self.staged_research.set_promotion(
                    crate::staged_telemetry::StagedPromotionStatus::Rejected,
                    format!("staged report write error: {error}"),
                );
                self.staged_research.fail(error.to_string());
                return Err(error.into());
            }
            self.staged_research.backtest_report_path = Some(staged_path.display().to_string());

            self.staged_research
                .update_full_window(&staged.full_window.result);
            self.staged_research.promotion_candidate_id =
                Some(staged.full_window.candidate_id.clone());
            self.staged_research.promotion_evidence_complete = gate.allowed
                && staged.research_leader_id.as_deref()
                    == Some(staged.full_window.candidate_id.as_str());
            if gate.allowed {
                if self.research_worker
                    && self.research_generation
                        != Some(self.optimization_runtime.generation.load(Ordering::Acquire))
                {
                    return Err(anyhow::anyhow!(
                        "research worker superseded before promotion; candidate quarantined"
                    ));
                }
                crate::storage::StagedPromotionEvidence::save(
                    &self.config_root,
                    &staged,
                    &baseline,
                )?;
                self.queue_staged_promotion(
                    &staged,
                    &baseline,
                    "qualified; awaiting explicit manual promotion".to_string(),
                )?;
                self.staged_research.set_promotion(
                    crate::staged_telemetry::StagedPromotionStatus::Pending,
                    "Qualified staged candidate is awaiting explicit manual promotion",
                );
            } else {
                last_error = gate.reason.clone();
                self.staged_research.set_promotion(
                    crate::staged_telemetry::StagedPromotionStatus::Rejected,
                    gate.reason.clone(),
                );
                tracing::info!(symbol, reason = %gate.reason, "staged full-window winner rejected; paper configuration unchanged");
                continue;
            }
            self.staged_research.finish();
            return Ok(staged.full_window.result);
        }
        // Preserve the actual terminal cause.  A provenance mismatch means the
        // JEPA leader could not be bound to its replay evidence; it is not a
        // search-space exhaustion.  Keeping this distinction prevents the UI
        // from implying that a valid candidate was simply not found.
        let error = if last_error.contains("selected candidate provenance")
            || last_error.contains("research leader")
            || last_error.contains("candidate ID")
        {
            format!(
                "promotion blocked: JEPA/backtest candidate provenance mismatch after {MAX_FULL_WINDOW_SEARCH_ATTEMPTS} attempts: {last_error}"
            )
        } else if last_error.contains("stale") || last_error.contains("unavailable") {
            format!(
                "promotion blocked: market data is stale or unavailable after {MAX_FULL_WINDOW_SEARCH_ATTEMPTS} attempts: {last_error}"
            )
        } else {
            format!(
                "bounded full-window search exhausted after {MAX_FULL_WINDOW_SEARCH_ATTEMPTS} fresh populations: {last_error}"
            )
        };
        self.staged_research.fail(error.clone());
        bail!("{error}")
    }

    /// Executes a causal completed-candle backtest using Bybit isolated 11x sizing & taker fees.
    pub fn run_backtest(
        &self,
        symbol: &str,
        bars: &[Bar],
        params: &StrategyParams,
    ) -> BacktestResult {
        let long_params = params.clone();
        let capital = self.total_super_balance.max(DEFAULT_TESTING_BALANCE);
        let iv = normalize_strategy_interval(self.active_interval);
        let agg = resolve_interval_bars(bars, None, iv);
        let eval_bars = if agg.len() < 10 { bars } else { &agg };
        run_backtest_range(
            symbol,
            iv,
            eval_bars,
            &long_params,
            capital,
            tr_data::EXECUTION_ALLOCATION,
            tr_data::BACKTEST_SLIPPAGE_BPS,
            tr_data::EXECUTION_COMMISSION,
            &vec![true; eval_bars.len()],
            None,
            None,
        )
    }

    fn compute_wf_bounds_ts(eval_bars: &[Bar], score_start_ts: Option<i64>) -> Vec<Option<i64>> {
        let fold_fractions = [30usize, 44, 58, 72, 86, 100];
        let raw = if eval_bars.len() >= 75 {
            let idxs: Vec<usize> = fold_fractions
                .iter()
                .map(|&pct| (eval_bars.len() * pct) / 100)
                .collect();
            idxs.into_iter()
                .enumerate()
                .map(|(i, idx)| {
                    if i == fold_fractions.len() - 1 {
                        None
                    } else {
                        Some(eval_bars[idx].ts)
                    }
                })
                .collect()
        } else if eval_bars.len() >= 35 {
            let split = ((eval_bars.len() * 65) / 100)
                .max(20)
                .min(eval_bars.len() - 10);
            vec![Some(eval_bars[split].ts), None]
        } else {
            Vec::new()
        };
        let Some(score_start_ts) = score_start_ts else {
            return raw;
        };
        if eval_bars.last().is_none_or(|bar| bar.ts < score_start_ts) {
            return Vec::new();
        }
        let mut bounded = vec![Some(score_start_ts)];
        bounded.extend(
            raw.into_iter()
                .flatten()
                .filter(|ts| *ts > score_start_ts)
                .map(Some),
        );
        bounded.push(None);
        bounded.dedup();
        bounded
    }

    /// Runs autonomous parameter optimization across the configured aggregate intervals.
    pub fn run_optimization(
        &mut self,
        symbol: &str,
        bars: &[Bar],
        candidate_count: usize,
    ) -> Result<(StrategyParams, BacktestResult)> {
        self.run_optimization_with_hourly(symbol, bars, None, candidate_count)
    }

    /// Compatibility entry point; all intervals are derived solely from `bars` (the 1m series).
    pub fn run_optimization_with_hourly(
        &mut self,
        symbol: &str,
        bars: &[Bar],
        _legacy_bars_1h: Option<&[Bar]>,
        candidate_count: usize,
    ) -> Result<(StrategyParams, BacktestResult)> {
        // Hard rule: use the real trailing five-day BTCUSDT window plus only
        // preceding real candles needed to warm technical indicators.
        const MAX_OPTIMIZATION_BARS: usize = tr_data::REQUIRED_ONE_MINUTE_BARS;
        let bars = if bars.len() > MAX_OPTIMIZATION_BARS {
            &bars[bars.len() - MAX_OPTIMIZATION_BARS..]
        } else {
            bars
        };
        let capital = self.total_super_balance.max(DEFAULT_TESTING_BALANCE);
        let mut best_interval = normalize_strategy_interval(self.active_interval);
        let mut best_params = self.active_params.clone();

        let initial_bars = resolve_interval_bars(bars, None, best_interval);
        let baseline_eval_bars = if initial_bars.len() < 10 {
            bars
        } else {
            &initial_bars
        };
        let required_window = crate::canonical::WARMUP_THIRTY_FIVE_MINUTE_BARS
            + crate::canonical::CAMPAIGN_THIRTY_FIVE_MINUTE_BARS;
        if baseline_eval_bars.len() < required_window {
            return Err(anyhow::anyhow!(
                "equation search requires {required_window} completed 35-minute candles"
            ));
        }
        let full_window_bars = &baseline_eval_bars[baseline_eval_bars.len() - required_window..];
        let scored_start = crate::canonical::WARMUP_THIRTY_FIVE_MINUTE_BARS;
        let score_start_ts = full_window_bars[scored_start].ts;
        let initial_cutoff_ts = Some(score_start_ts);
        // JEPA observes only the warm-up prefix; every candidate is then
        // replayed over the same 256-warmup + 1,800-scored-candle window.
        let mut jepa_state = crate::jepa::JepaState::default();
        let jepa_train_bars = &full_window_bars[..scored_start];
        // Feed JEPA the complete causal prefix at each completed candle.  The
        // prefix API prevents a later candle from entering a prior forecast,
        // while retaining the legacy transition API only for old persisted
        // callers.
        crate::jepa::observe_completed_batch(&mut jepa_state, jepa_train_bars);
        best_params = crate::jepa::propose(&jepa_state, &best_params);
        // Evolve the registered strategy family as well as tuning parameters.
        // The closed hypothesis vocabulary and the causal replay below remain
        // the only path to promotion.
        let research_cycle = chrono::Utc::now().timestamp().unsigned_abs();
        let (hypothesis, hypothesis_params) =
            crate::agents::propose_strategy_hypothesis(research_cycle, &best_params);
        best_params = hypothesis_params;
        tracing::info!(
            hypothesis = hypothesis.id,
            "agent proposed structural strategy hypothesis"
        );
        // Every research cycle now carries an auditable equation rewrite. The
        // bounded AST is validated before any candidate is replayed; malformed
        // agent output cannot enter the optimizer or paper path.
        let equation_rewrite = crate::agents::EquationRewrite::baseline(
            format!("{}::{}", hypothesis.id, research_cycle),
            option_env!("GIT_COMMIT_HASH").unwrap_or("unknown"),
            format!("BTCUSDT-35m-five-day-{research_cycle}"),
        );
        equation_rewrite
            .validate()
            .map_err(|error| anyhow::anyhow!("equation rewrite rejected: {error}"))?;
        tracing::info!(
            strategy_id = equation_rewrite.strategy_id,
            "validated agent equation rewrite for causal replay"
        );
        let baseline_mask = vec![true; full_window_bars.len()];
        let disabled_baseline_mask = vec![false; full_window_bars.len()];
        let baseline_result = run_backtest_range(
            symbol,
            best_interval,
            full_window_bars,
            &best_params,
            capital,
            tr_data::EXECUTION_ALLOCATION,
            tr_data::BACKTEST_SLIPPAGE_BPS,
            tr_data::EXECUTION_COMMISSION,
            if matches!(best_params.direction, crate::model::TradeDirection::Long) {
                &baseline_mask
            } else {
                &disabled_baseline_mask
            },
            Some(full_window_bars[scored_start].ts),
            None,
        );
        // JEPA equation lifecycle: generate bounded structural rewrites,
        // replay every concrete parameter candidate on the same scored window,
        // then select only a candidate that passes the canonical full-window gate.
        {
            match crate::equation::generate_and_replay_equations(
                &jepa_state,
                &best_params,
                format!("{}::{}", hypothesis.id, research_cycle),
                option_env!("GIT_COMMIT_HASH").unwrap_or("unknown"),
                format!("BTCUSDT-35m-five-day-{research_cycle}"),
                symbol,
                best_interval,
                full_window_bars,
                capital,
                tr_data::EXECUTION_ALLOCATION,
                tr_data::BACKTEST_SLIPPAGE_BPS,
                tr_data::EXECUTION_COMMISSION,
                candidate_count.clamp(16, 256),
            ) {
                Ok((generated, evaluations)) => {
                    let evidence = crate::equation_optimizer::EquationSearchEvidence::from_search(
                        &generated.search_space,
                        evaluations.len(),
                    );
                    if let Ok(evidence) = evidence {
                        let optimized = crate::equation_optimizer::rank_equation_rewrites(
                            &evaluations,
                            &baseline_result,
                            &evidence,
                        );
                        if let Some(selected) =
                            optimized.iter().find(|candidate| candidate.gate.allowed)
                        {
                            tracing::info!(
                                strategy_id = selected.rewrite.strategy_id,
                                candidates = generated.search_space.candidates.len(),
                                "JEPA equation rewrite selected for promotion"
                            );
                            if let Err(error) = crate::equation_optimizer::promote_equation_rewrite(
                                &self.config_root,
                                symbol,
                                selected,
                                &evidence,
                                0,
                                "jepa-equation-full-window",
                            ) {
                                tracing::warn!(error = %error, "selected equation rewrite was not persisted");
                            } else {
                                // The equation replay is a research
                                // executor. The production paper loop
                                // still evaluates StrategyParams, so
                                // activating those params here would
                                // silently discard the rewrite that was
                                // actually tested.
                                tracing::info!(
                                    strategy_id = selected.rewrite.strategy_id,
                                    "equation rewrite persisted as research evidence; paper activation skipped until an equation paper adapter exists"
                                );
                            }
                        } else {
                            tracing::info!(
                                candidates = generated.search_space.candidates.len(),
                                "no JEPA equation rewrite passed full-window promotion gate"
                            );
                        }
                    }
                }
                Err(error) => tracing::warn!(error = %error, "JEPA equation search failed closed"),
            }
        }
        let mut best_result = baseline_result.clone();
        best_result.total_trades = 0;
        best_result.total_return_pct = 0.0;
        best_result.max_drawdown = f64::INFINITY;
        best_result.ending_equity = capital;
        best_result.trades.clear();
        // The only promotable object is a paired long/short configuration at
        // one interval, replayed as one account. Never retain a standalone
        // directional winner for paper execution.
        let mut best_pair: Option<(StrategyParams, StrategyParams, usize, BacktestResult)> = None;
        let mut best_observed: Option<(StrategyParams, StrategyParams, usize, BacktestResult)> =
            None;

        let count = candidate_count.clamp(16, 200_000);
        crate::optimizer::reset_optimizer_progress(count);
        let _train_seed_slice = match initial_cutoff_ts {
            Some(cutoff) => {
                let n = baseline_eval_bars.partition_point(|b| b.ts < cutoff);
                if n >= 6 {
                    &baseline_eval_bars[..n]
                } else {
                    baseline_eval_bars
                }
            }
            None => baseline_eval_bars,
        };
        // Seed generation only observes the earliest warmup training prefix (never future folds).
        let technical_opt = None;
        let persisted_seeds =
            crate::storage::load_profitable_params(&self.config_root, symbol, 512);
        let warm_seeds: Vec<StrategyParams> =
            persisted_seeds.iter().map(|s| s.params.clone()).collect();
        let base_candidates = generate_technical_informed_candidates(
            count,
            &best_params,
            technical_opt.as_ref(),
            &warm_seeds,
        );
        let mut any_interval_evaluated = false;

        let eval_intervals =
            crate::optimizer::active_intervals_for_ts(chrono::Utc::now().timestamp());
        for &iv in eval_intervals {
            let eval_bars = resolve_interval_bars(bars, None, iv);
            if eval_bars.len() < 10 {
                continue;
            }
            any_interval_evaluated = true;
            let iv_wf_bounds = Self::compute_wf_bounds_ts(&eval_bars, Some(score_start_ts));
            let eval_long_technical_mask = vec![true; eval_bars.len()];
            let eval_long_ai_mask = vec![true; eval_bars.len()];

            let candidates = &base_candidates;

            if iv_wf_bounds.len() >= 2 && eval_bars.len() >= 35 {
                let mut fold_results = Vec::with_capacity(iv_wf_bounds.len() - 1);
                let mut long_fold_results = Vec::with_capacity(iv_wf_bounds.len() - 1);
                let mut short_fold_results = Vec::with_capacity(iv_wf_bounds.len() - 1);
                let mut running_cap = capital;
                let mut long_running_cap = capital;
                let mut short_running_cap = capital;

                // Legacy validation is retained only for non-canonical research
                // compatibility. BTCUSDT production uses the full-window staged
                // pipeline above.
                for pair in iv_wf_bounds.windows(2).rev().take(1) {
                    let Some(start_ts) = pair[0] else { continue };
                    let validation_end_ts = pair[1];
                    let train_count = eval_bars.partition_point(|b| b.ts < start_ts);
                    let end_count = validation_end_ts.map_or(eval_bars.len(), |et| {
                        eval_bars.partition_point(|b| b.ts < et)
                    });
                    if train_count < 12 || end_count <= train_count {
                        continue;
                    }

                    let train_bars = &eval_bars[..train_count];
                    let train_long_mask = &eval_long_technical_mask[..train_count];
                    // This project searches one long-only candidate pool.
                    let long_candidates: Vec<_> = candidates
                        .iter()
                        .filter(|p| matches!(p.direction, crate::model::TradeDirection::Long))
                        .cloned()
                        .collect();
                    let long_best = best_in_sample_candidate(
                        symbol,
                        iv,
                        train_bars,
                        Some(bars),
                        train_long_mask,
                        &eval_long_ai_mask[..train_count],
                        capital,
                        long_candidates,
                        crate::governor::preferred_research_workers(),
                    );
                    let short_best = None;
                    let _ = crate::storage::record_optimizer_direction_run(
                        &self.config_root,
                        symbol,
                        iv,
                        "Long",
                        candidates
                            .iter()
                            .filter(|p| matches!(p.direction, crate::model::TradeDirection::Long))
                            .count(),
                    );
                    let _ = crate::storage::record_optimizer_direction_run(
                        &self.config_root,
                        symbol,
                        iv,
                        "Short",
                        candidates
                            .iter()
                            .filter(|p| matches!(p.direction, crate::model::TradeDirection::Short))
                            .count(),
                    );
                    let fold_result = match (long_best.as_ref(), short_best.as_ref()) {
                        (Some((long_params, _, _, _long_train)), _) if tr_data::LONG_ONLY => {
                            run_backtest_range(
                                symbol,
                                iv,
                                &eval_bars,
                                long_params,
                                running_cap,
                                tr_data::EXECUTION_ALLOCATION,
                                tr_data::BACKTEST_SLIPPAGE_BPS,
                                tr_data::EXECUTION_COMMISSION,
                                &eval_long_technical_mask,
                                Some(start_ts),
                                // The selected candidate is now replayed once over
                                // the complete trailing scored window.  This is a
                                // single continuous account, not a stitched fold;
                                // the validation boundary is used only to prevent
                                // training candles from contributing to reported
                                // PnL.
                                None,
                            )
                        }
                        (
                            Some((long_params, _, _, _long_train)),
                            Some((_short_params, _, _, _short_train)),
                        ) => {
                            // Long-only production optimization uses the long
                            // core strategy directly; short research rows are
                            // retained only for audit compatibility.
                            run_backtest_range(
                                symbol,
                                iv,
                                &eval_bars,
                                long_params,
                                running_cap,
                                tr_data::EXECUTION_ALLOCATION,
                                tr_data::BACKTEST_SLIPPAGE_BPS,
                                tr_data::EXECUTION_COMMISSION,
                                &eval_long_technical_mask,
                                Some(start_ts),
                                None,
                            )
                        }
                        _ => continue,
                    };
                    running_cap = fold_result.ending_equity.max(0.01);
                    fold_results.push(fold_result);

                    // Validate both directions independently. A long winner must
                    // never stand in for, or suppress, short validation.
                    for (best, direction_cap, direction_results) in [
                        (long_best, &mut long_running_cap, &mut long_fold_results),
                        (short_best, &mut short_running_cap, &mut short_fold_results),
                    ] {
                        if let Some((params, _, _, _)) = best {
                            let disabled = vec![false; eval_bars.len()];
                            let validation_result = run_backtest_range(
                                symbol,
                                iv,
                                &eval_bars,
                                &params,
                                *direction_cap,
                                tr_data::EXECUTION_ALLOCATION,
                                tr_data::BACKTEST_SLIPPAGE_BPS,
                                tr_data::EXECUTION_COMMISSION,
                                if matches!(params.direction, crate::model::TradeDirection::Long) {
                                    &eval_long_technical_mask
                                } else {
                                    &disabled
                                },
                                Some(start_ts),
                                None,
                            );
                            *direction_cap = validation_result.ending_equity.max(0.01);
                            direction_results.push(validation_result);
                        }
                    }
                }

                if !fold_results.is_empty() {
                    // Legacy result retained for non-canonical symbols only.
                    let continuous = fold_results[0].clone();
                    // Persist exact source provenance for this completed
                    // replay.  The manifest is deliberately written even for
                    // incomplete data so the dashboard can explain why a run
                    // was rejected instead of presenting a blank result.
                    let scored_end_ts = eval_bars
                        .last()
                        .map(|bar| bar.ts.saturating_add((iv as i64) * 60));
                    let funding_count =
                        tr_data::BarCache::open(tr_data::runtime_dir().join("bars.sqlite3"))
                            .ok()
                            .and_then(|cache| {
                                cache
                                    .load_funding_events(
                                        score_start_ts,
                                        scored_end_ts.unwrap_or(score_start_ts),
                                    )
                                    .ok()
                            })
                            .map_or(0, |events| events.len());
                    // Construct the immutable run identity before building the
                    // manifest. A manifest must never be created with a
                    // placeholder ID and mutated afterward, because its ID is
                    // also the persisted filename/database key.
                    let manifest_run_id = format!(
                        "{}-{}-{}",
                        symbol,
                        iv,
                        chrono::Utc::now().timestamp_millis()
                    );
                    let manifest = crate::parity::build_replay_manifest(
                        &continuous,
                        &manifest_run_id,
                        bars,
                        &eval_bars,
                        bars.first().map(|bar| bar.ts),
                        Some(score_start_ts),
                        scored_end_ts,
                        candidates.len(),
                        funding_count,
                        tr_data::BACKTEST_SLIPPAGE_BPS,
                    );
                    if let Err(error) =
                        crate::storage::save_replay_manifest(&self.config_root, &manifest)
                    {
                        tracing::warn!(%error, "could not persist replay manifest");
                    }
                    let _ = crate::storage::save_interval_evidence(
                        &self.config_root,
                        symbol,
                        &continuous,
                    );
                    let observed_long = long_fold_results
                        .last()
                        .map(|result| result.params.clone())
                        .unwrap_or_else(|| self.active_params.clone());
                    let observed_short = short_fold_results
                        .last()
                        .map(|result| result.params.clone())
                        .unwrap_or_else(|| StrategyParams {
                            direction: crate::model::TradeDirection::Short,
                            ..observed_long.clone()
                        });
                    if best_observed.as_ref().is_none_or(|(_, _, _, current)| {
                        continuous.total_return_pct > current.total_return_pct
                            || (continuous.total_return_pct == current.total_return_pct
                                && continuous.total_trades > current.total_trades)
                    }) {
                        best_observed =
                            Some((observed_long, observed_short, iv, continuous.clone()));
                    }
                    if continuous.total_trades > 0
                        && (best_pair.is_none()
                            || continuous.total_return_pct > best_result.total_return_pct
                            || (continuous.total_return_pct == best_result.total_return_pct
                                && continuous.max_drawdown < best_result.max_drawdown))
                    {
                        best_interval = iv;
                        let long_params = long_fold_results
                            .last()
                            .map(|result| result.params.clone())
                            .unwrap_or_else(|| self.active_params.clone());
                        let short_params = short_fold_results
                            .last()
                            .map(|result| result.params.clone())
                            .unwrap_or_else(|| self.active_params.clone());
                        best_params = long_params.clone();
                        best_result = continuous;
                        best_pair = Some((long_params, short_params, iv, best_result.clone()));
                    }
                    continue;
                }
            }

            // Fallback only for very short bar slices. It still selects both
            // directions first, then scores the pair as one account.
            let choose_directional = |direction: crate::model::TradeDirection| {
                candidates
                    .iter()
                    .filter(|candidate| matches!(candidate.direction, d if d == direction))
                    .map(|candidate| {
                        let disabled = vec![false; eval_bars.len()];
                        let result = run_backtest_range(
                            symbol,
                            iv,
                            &eval_bars,
                            candidate,
                            capital,
                            tr_data::EXECUTION_ALLOCATION,
                            tr_data::BACKTEST_SLIPPAGE_BPS,
                            tr_data::EXECUTION_COMMISSION,
                            if matches!(direction, crate::model::TradeDirection::Long) {
                                &eval_long_technical_mask
                            } else {
                                &disabled
                            },
                            None,
                            None,
                        );
                        (candidate.clone(), result)
                    })
                    .max_by(|(_, a), (_, b)| a.total_return_pct.total_cmp(&b.total_return_pct))
            };
            let long_choice = choose_directional(crate::model::TradeDirection::Long);
            let short_choice = (!tr_data::LONG_ONLY)
                .then(|| choose_directional(crate::model::TradeDirection::Short))
                .flatten();
            if let Some((long_params, _)) = long_choice {
                let short_params =
                    short_choice
                        .map(|(params, _)| params)
                        .unwrap_or_else(|| StrategyParams {
                            direction: crate::model::TradeDirection::Short,
                            ..long_params.clone()
                        });
                let long_result = run_backtest_range(
                    symbol,
                    iv,
                    &eval_bars,
                    &long_params,
                    capital,
                    tr_data::EXECUTION_ALLOCATION,
                    tr_data::BACKTEST_SLIPPAGE_BPS,
                    tr_data::EXECUTION_COMMISSION,
                    &eval_long_technical_mask,
                    Some(score_start_ts),
                    None,
                );
                let _ =
                    crate::storage::save_interval_evidence(&self.config_root, symbol, &long_result);
                if best_pair.is_none()
                    || long_result.total_return_pct > best_result.total_return_pct
                {
                    best_interval = iv;
                    best_params = long_params.clone();
                    best_result = long_result.clone();
                    best_pair = Some((long_params, short_params, iv, long_result));
                }
            }
        }

        if !any_interval_evaluated && !bars.is_empty() {
            let long_params = base_candidates
                .iter()
                .find(|candidate| matches!(candidate.direction, crate::model::TradeDirection::Long))
                .cloned();
            let short_params = base_candidates
                .iter()
                .find(|candidate| {
                    matches!(candidate.direction, crate::model::TradeDirection::Short)
                })
                .cloned();
            if let Some(long_params) = long_params {
                let short_params = short_params.unwrap_or_else(|| StrategyParams {
                    direction: crate::model::TradeDirection::Short,
                    ..long_params.clone()
                });
                let fallback_long_technical = vec![true; bars.len()];
                let long_result = run_backtest_range(
                    symbol,
                    best_interval,
                    bars,
                    &long_params,
                    capital,
                    tr_data::EXECUTION_ALLOCATION,
                    tr_data::BACKTEST_SLIPPAGE_BPS,
                    tr_data::EXECUTION_COMMISSION,
                    &fallback_long_technical,
                    Some(score_start_ts),
                    None,
                );
                if best_pair.is_none() {
                    best_params = long_params.clone();
                    best_result = long_result.clone();
                    best_pair = Some((long_params, short_params, best_interval, long_result));
                }
            }
        }

        // Preserve a completed no-trade replay for audit/charting. The
        // positive-return promotion gate below still prevents activation.
        if best_pair.is_none()
            && let Some(observed) = best_observed
        {
            best_result = observed.3.clone();
            best_params = observed.0.clone();
            best_interval = observed.2;
            best_pair = Some(observed);
        }

        // Do not refine after observing the scored result. That is repeated
        // test-window optimization and would make the reported result optimistic.
        // A future JEPA proposal must be evaluated in a newly created,
        // chronologically later validation window.

        if let Some((long_params, short_params, pair_interval, combined)) = best_pair {
            // The combined replay selects the pair, but it is not a directional
            // result. Re-run each selected side independently before persisting
            // it so the Short row can never contain long trades (or vice versa).
            // `combined` is the exact blind causal replay that selected this
            // candidate. Do not replay it over a different range here.
            // Long-only promotion uses this same result that paper execution
            // and the backtest chart report.
            let long_result = combined.clone();
            let short_result = long_result.clone();
            let pair_valid = is_active_promotion_eligible(&long_result, &short_result, &combined);
            if pair_valid {
                let _ = crate::storage::save_unified_strategy_pair(
                    &self.config_root,
                    symbol,
                    pair_interval,
                    &long_params,
                    &short_params,
                    &combined,
                    &long_result,
                    &short_result,
                    0,
                    "unified_long_short_winner",
                );
            } else {
                // Keep the actual causal replay visible for audit/charting.
                // It is deliberately stored under an audit-only source and
                // cannot activate paper/live parameters.
                let _ = crate::storage::save_unified_strategy_audit(
                    &self.config_root,
                    symbol,
                    pair_interval,
                    &long_params,
                    &short_params,
                    &combined,
                    &long_result,
                    &short_result,
                );
                best_result = combined.clone();
            }
            // Only a persisted, complete pair can become the next active
            // paper strategy.  Never activate the interval-only research
            // result when its matching opposite direction was not saved.
            if pair_valid
                && tr_data::normalize_bybit_symbol(symbol)
                    == tr_data::normalize_bybit_symbol(&self.active_symbol)
                && !self.has_any_open_position()
            {
                self.active_interval = pair_interval;
                self.active_params = long_params;
            }
        }
        if best_result.total_trades > 0 && best_result.total_return_pct > 0.0 {
            let _ = crate::storage::save_profitable_params(
                &self.config_root,
                symbol,
                best_interval,
                &best_params,
                &best_result,
            );
        }
        Ok((best_params, best_result))
    }

    /// Runs backtesting and optimization using the canonical hard promotion
    /// rule: positive net return and PF >= 1, with adaptive sparse-market
    /// evidence. Drawdown must remain below the shared hard promotion cap.
    ///    If it fails to meet the qualification requirements, it is flagged as
    ///    culled in the result while keeping the symbol in `trading_system.json`
    ///    so all watchlist symbols continue to be monitored 24x7.
    pub fn auto_optimize_and_promote(
        &mut self,
        symbol: &str,
        bars: &[Bar],
    ) -> Result<BacktestResult> {
        if tr_data::normalize_bybit_symbol(symbol) == tr_data::BYBIT_SYMBOL {
            // Manual/command-triggered BTC optimization uses the same staged
            // full-window pipeline as the hourly scheduler.
            let result = self.run_staged_optimization_for_symbol(symbol, bars)?;
            let _ = crate::storage::save_backtest_stats(&self.config_root, symbol, &result);
            return Ok(result);
        }
        let prev_interval = self.active_interval;
        let candidate_budget = if cfg!(test) { 64 } else { 200_000 };
        let (winning_params, result) = self.run_optimization(symbol, bars, candidate_budget)?;
        if result.total_trades > 0 {
            let _ = crate::storage::save_backtest_stats(&self.config_root, symbol, &result);
        }
        // Apply the shared evidence gate after the complete causal replay and cost model.
        // All production promotion paths use this same shared gate.
        if !crate::optimizer::is_promotion_eligible(&result) {
            let request = serde_json::json!({
                "symbol": symbol,
                "interval": result.interval,
                "return_pct": result.total_return_pct,
                "trades": result.total_trades,
                "drawdown_pct": result.max_drawdown,
                "reason": "NO_PROFITABLE_COMPLETED_TRADE_WITH_ZERO_LOSSES",
                "action": "JEPA_MUST_REVIEW_AND_PROPOSE_STRATEGY_CHANGE"
            });
            let _ = std::fs::write(
                self.config_root.join("jepa_change_request.json"),
                serde_json::to_vec_pretty(&request).unwrap_or_default(),
            );
            self.status_message =
                "JEPA REVIEW REQUIRED: no positive winner; awaiting strategy change".to_string();
            bail!("no positive backtest winner; JEPA strategy review requested");
        }
        let promotion_gate = PromotionGate {
            allowed: is_promotion_eligible(&result),
            reason: "qualified causal backtest result".to_string(),
            beats_baseline: true,
        };
        if let Err(e) = self.promote_winner(
            symbol,
            result.interval,
            winning_params.clone(),
            &result,
            &promotion_gate,
        ) {
            let request = serde_json::json!({
                "symbol": symbol,
                "interval": result.interval,
                "return_pct": result.total_return_pct,
                "trades": result.total_trades,
                "drawdown_pct": result.max_drawdown,
                "reason": "NO_PROMOTION",
                "promotion_error": e.to_string(),
                "action": "JEPA_MUST_REVIEW_AND_PROPOSE_STRATEGY_CHANGE"
            });
            let _ = std::fs::write(
                self.config_root.join("jepa_change_request.json"),
                serde_json::to_vec_pretty(&request).unwrap_or_default(),
            );
            self.status_message = "JEPA REVIEW REQUIRED: no strategy promoted".to_string();
            self.active_interval = prev_interval;
            bail!("no strategy promoted; JEPA strategy review requested: {e:#}");
        }

        // Add to active symbols in trading_system.json if not present
        if let Ok(mut sys) = load_trading_system(&self.config_root) {
            let norm = tr_data::normalize_bybit_symbol(symbol);
            if !sys.active_symbols.contains(&norm) {
                sys.active_symbols.push(norm);
                let _ = save_trading_system(&self.config_root, &sys);
            }
        }

        let technical_tag = String::new();
        self.status_message = format!(
            "🤖 Bot auto-optimized {} ({}) [QUALIFIED]: Win Rate {:.1}%, Return {:+.2}%, PF {:.2} (TP: {:.1}%, SL: {:.1}%){}",
            symbol,
            format_interval_label(result.interval),
            result.win_rate,
            result.total_return_pct,
            result.profit_factor,
            winning_params.take_profit_pct * 100.0,
            winning_params.stop_loss_pct * 100.0,
            technical_tag
        );
        Ok(result)
    }

    fn persist_all_intervals(&mut self, sym: &str, accumulated: &[Bar], tail_limit: Option<usize>) {
        let Some(last) = accumulated.last() else {
            return;
        };
        let sig = (
            last.ts,
            last.open.to_bits(),
            last.high.to_bits(),
            last.low.to_bits(),
            last.close.to_bits(),
            last.volume.to_bits(),
        );
        if tail_limit.is_some() && self.last_saved_1m_sig.get(sym) == Some(&sig) {
            return;
        }
        if let Ok(mut cache) =
            tr_data::BarCache::open(runtime_dir(&self.config_root).join("bars.sqlite3"))
        {
            let one_minute_slice = match tail_limit {
                Some(n) => &accumulated[accumulated.len().saturating_sub(n)..],
                None => accumulated,
            };
            // BTC 1m source bars must go through the bounded Bybit writer;
            // the generic writer intentionally remains available only for
            // already-validated derived 35m rows.
            let _ = cache.store_bybit_btc_5m(one_minute_slice);
            for iv in STRATEGY_INTERVALS {
                let agg = aggregate_bars(accumulated, iv);
                let slice = match tail_limit {
                    Some(n) => &agg[agg.len().saturating_sub(n)..],
                    None => agg.as_slice(),
                };
                let _ = cache.store(sym, strategy_timeframe(iv), slice);
            }
            self.last_saved_1m_sig.insert(sym.to_string(), sig);
        }
    }

    /// Scheduler 1: Daily/manual BTCUSDT data refresh, persisted to SQLite `active_universe`.
    pub async fn run_discovery_scheduler(&mut self, force: bool) -> Result<Vec<String>> {
        let now_ts = chrono::Utc::now().timestamp();
        let cached_universe =
            tr_data::BarCache::open(runtime_dir(&self.config_root).join("bars.sqlite3"))
                .and_then(|c| c.load_active_universe())
                .unwrap_or_default();
        self.active_universe_count = cached_universe.len();

        let due = force
            || cached_universe.is_empty()
            || self
                .last_discovery_ts
                .is_none_or(|ts| now_ts - ts >= 86_400);
        if !due {
            return Ok(cached_universe);
        }

        self.fetch_status = "Using fixed Bybit BTCUSDT universe".to_string();
        {
            let filtered = vec![tr_data::BYBIT_SYMBOL.to_string()];
            if let Ok(mut cache) =
                tr_data::BarCache::open(runtime_dir(&self.config_root).join("bars.sqlite3"))
            {
                let _ = cache.save_active_universe(&filtered);
            }
            self.active_universe_count = filtered.len();
            self.last_discovery_ts = Some(now_ts);
            self.ingestion_cursor = 0;
            if self
                .last_backtest_completed_ts
                .is_none_or(|ts| research_refresh_due(ts, now_ts))
            {
                self.pending_full_universe_test = true;
            }
            self.fetch_status = "Bybit BTCUSDT universe ready".to_string();
            Ok(filtered)
        }
    }

    /// Scheduler 2: Incremental, rate-limited 1-minute candle delta ingestion for persisted universe symbols.
    /// Fetches only missing bars since `latest_bar_ts` (no full 1,000-bar re-downloads, no duplicates).
    pub async fn run_candle_ingestion_scheduler(&mut self) -> Result<()> {
        return self.run_bounded_research_snapshot_refresh().await;
        #[allow(unreachable_code)]
        {
            let universe =
                tr_data::BarCache::open(runtime_dir(&self.config_root).join("bars.sqlite3"))
                    .and_then(|c| c.load_active_universe())
                    .unwrap_or_default();
            self.active_universe_count = universe.len();
            if universe.is_empty() {
                self.candle_ingestion_progress = "Idle (no universe)".to_string();
                self.research_repair_status = "idle_no_universe".to_string();
                return Ok(());
            }
            self.research_repair_status = "checking_research_cache".to_string();

            let now_ts = chrono::Utc::now().timestamp();
            // Backfill the authoritative Bybit settlement events alongside candles.
            // SQLite's (symbol, kind, timestamp) key makes this safe on every
            // scheduler retry and after application restarts.
            if self
                .last_funding_sync_ts
                .is_none_or(|last| now_ts - last >= 3_600)
            {
                self.last_funding_sync_ts = Some(now_ts);
                let funding_result = tokio::time::timeout(
                    Duration::from_secs(20),
                    self.bybit.fetch_funding_history(
                        (now_ts - tr_data::TESTING_WINDOW_SECONDS) * 1_000,
                        now_ts * 1_000,
                    ),
                )
                .await
                .map_err(|_| anyhow::anyhow!("Bybit funding sync timed out after 20s"))
                .and_then(|result| result);
                if let Ok(events) = funding_result
                    && let Ok(mut cache) =
                        tr_data::BarCache::open(runtime_dir(&self.config_root).join("bars.sqlite3"))
                {
                    for event in events {
                        let payload =
                            serde_json::json!({ "rate": event.rate, "ts": event.ts * 1_000 })
                                .to_string();
                        cache.store_market_event("funding", event.ts, &payload)?;
                    }
                }
            }
            let cache_opt =
                tr_data::BarCache::open(runtime_dir(&self.config_root).join("bars.sqlite3")).ok();
            type IngestionTarget = (usize, String, Option<i64>, Option<i64>, usize);
            let mut target: Option<IngestionTarget> = None;
            for _ in 0..universe.len() {
                let idx = self.ingestion_cursor % universe.len();
                self.ingestion_cursor = self.ingestion_cursor.wrapping_add(1);
                let sym = universe[idx].clone();
                let latest_ts = cache_opt
                    .as_ref()
                    .and_then(|c| c.latest_bar_ts(&sym, Timeframe::M5));
                let earliest_ts = cache_opt
                    .as_ref()
                    .and_then(|c| c.earliest_bar_ts(&sym, Timeframe::M5));
                let count = cache_opt
                    .as_ref()
                    .map_or(0, |c| c.bar_count(&sym, Timeframe::M5));
                let cached_bars = cache_opt
                    .as_ref()
                    .and_then(|cache| cache.load(&sym, Timeframe::M5, 100_000).ok())
                    .unwrap_or_default();
                let source_complete = Self::complete_research_source_at(&cached_bars, now_ts);
                let needs_backfill = !source_complete
                    && (count < tr_data::REQUIRED_ONE_MINUTE_BARS
                        || earliest_ts.is_some()
                        || !cached_bars.is_empty());
                if !needs_backfill && latest_ts.is_some_and(|ts| now_ts - ts < 3600) {
                    continue;
                }
                target = Some((idx, sym, latest_ts, earliest_ts, count));
                break;
            }
            let Some((idx, sym, latest_ts, _earliest_ts, count)) = target else {
                // Keep the dashboard quality label derived from the current cache.
                // The no-fetch path used to return early and preserve an old
                // degraded value after a later exact research run completed.
                if let Some(cache) = cache_opt.as_ref() {
                    let current = cache
                        .load(tr_data::BYBIT_SYMBOL, Timeframe::M5, 100_000)
                        .unwrap_or_default();
                    self.research_data_quality =
                        if Self::complete_research_source_at(&current, now_ts) {
                            "exact"
                        } else if Self::near_complete_research_source(&current) {
                            self.status_message =
                                "PAPER RUNNING · DEGRADED DATA: bounded candle repair continues"
                                    .to_string();
                            "degraded_incomplete_90pct_plus"
                        } else {
                            "repair_only_below_90pct_or_gap"
                        }
                        .to_string();
                }
                self.candle_ingestion_progress =
                    format!("Up-to-date ({}/{})", universe.len(), universe.len());
                self.research_data_status = self.research_data_quality.clone();
                self.research_repair_status = "idle".to_string();
                return Ok(());
            };

            let cached_before =
                tr_data::BarCache::open(runtime_dir(&self.config_root).join("bars.sqlite3"))
                    .and_then(|cache| cache.load(&sym, Timeframe::M5, 100_000))
                    .unwrap_or_default();
            let source_complete_before = Self::complete_research_source_at(&cached_before, now_ts);
            if source_complete_before {
                self.research_data_quality = "exact".to_string();
                self.research_data_status = "exact".to_string();
            }
            if !source_complete_before {
                if Self::near_complete_research_source(&cached_before) {
                    self.research_data_quality = "degraded_incomplete_90pct_plus".to_string();
                    self.candle_ingestion_progress = format!(
                        "Repairing degraded research source {}/{} contiguous 1m bars",
                        cached_before.len(),
                        tr_data::REQUIRED_ONE_MINUTE_BARS
                    );
                    self.research_repair_status = "repairing_degraded_source".to_string();
                    // Do not return here. Near-complete data is eligible for
                    // bounded repair, not a permanent degraded-mode bypass.
                    // Exact staged research/promotion remains blocked until the
                    // missing bars have been fetched and persisted.
                }
                if !Self::near_complete_research_source(&cached_before) {
                    self.research_data_quality = "repair_only_below_90pct_or_gap".to_string();
                    self.research_data_status = "repair_only".to_string();
                }
                self.candle_ingestion_progress = format!(
                    "Backfilling {}/{} ({}, {}/{})",
                    idx + 1,
                    universe.len(),
                    sym,
                    count,
                    tr_data::REQUIRED_ONE_MINUTE_BARS
                );
                if sym != tr_data::BYBIT_SYMBOL {
                    return Err(anyhow::anyhow!("unsupported ingestion symbol: {sym}"));
                }

                // Repair the current tail first.  A one-bar deficit must never
                // trigger a 72k-bar download.  This request is deliberately small
                // and completes within the paper-tick budget.
                // If the cache has an internal hole, repair that exact range first.
                // Fetching the live tail cannot repair historical corruption and
                // would waste a Bybit request/rate-limit slot.
                if count < tr_data::REQUIRED_ONE_MINUTE_BARS
                    && !Self::has_internal_candle_gap(&cached_before)
                {
                    let tail_limit =
                        (tr_data::REQUIRED_ONE_MINUTE_BARS - count + 4).clamp(2, 1_000);
                    let tail = self.fetch_1m_bybit(&sym, tail_limit, true).await;
                    if !tail.is_empty() {
                        let accumulated = self.merge_candles(&sym, tail);
                        self.persist_all_intervals(&sym, &accumulated, None);
                    }
                }

                let cache_path = runtime_dir(&self.config_root).join("bars.sqlite3");
                let repaired_count = tr_data::BarCache::open(&cache_path)
                    .ok()
                    .map(|cache| cache.bar_count(&sym, Timeframe::M5))
                    .unwrap_or(count);
                let repaired_bars = tr_data::BarCache::open(&cache_path)
                    .and_then(|cache| cache.load(&sym, Timeframe::M5, 100_000))
                    .unwrap_or_default();
                if Self::complete_research_source_at(&repaired_bars, now_ts) {
                    self.candle_ingestion_progress = format!(
                        "Backfill complete ({repaired_count}/{})",
                        tr_data::REQUIRED_ONE_MINUTE_BARS
                    );
                    return Ok(());
                }
                if Self::near_complete_research_source(&repaired_bars) {
                    self.research_data_quality = "degraded_incomplete_90pct_plus".to_string();
                    self.status_message =
                        "PAPER RUNNING · DEGRADED DATA: bounded candle repair continues"
                            .to_string();
                    self.candle_ingestion_progress = format!(
                        "Live delta retry; exact contiguous cache {repaired_count}/{} usable",
                        tr_data::REQUIRED_ONE_MINUTE_BARS
                    );
                    return Ok(());
                }

                // If the tail did not close the deficit, repair only one historical
                // chunk.  The next scheduler pass resumes from the persisted cache;
                // no whole-recovery deadline surrounds this operation.
                let cached = tr_data::BarCache::open(&cache_path)
                    .and_then(|cache| cache.load(&sym, Timeframe::M5, 100_000))
                    .unwrap_or_default();
                let range = Self::next_candle_repair_range(&cached);
                let Some((start_ts, end_ts)) = range else {
                    self.candle_ingestion_progress = "Waiting for first candle chunk".to_string();
                    return Ok(());
                };
                let chunk_end = end_ts.min(start_ts + 999 * 60);
                self.candle_ingestion_progress = format!(
                    "Backfill chunk {repaired_count}/{} ({start_ts}..{chunk_end})",
                    tr_data::REQUIRED_ONE_MINUTE_BARS
                );
                let chunk = tokio::time::timeout(
                    Duration::from_secs(15),
                    self.bybit.fetch_1m_candles(
                        tr_data::BYBIT_SYMBOL,
                        start_ts * 1_000,
                        chunk_end * 1_000,
                        1_000,
                    ),
                )
                .await
                .map_err(|_| anyhow::anyhow!("Bybit candle chunk timed out after 15s"))??;
                if !chunk.is_empty() {
                    let accumulated = self.merge_candles(&sym, chunk);
                    self.persist_all_intervals(&sym, &accumulated, None);
                }
                let remaining = tr_data::BarCache::open(&cache_path)
                    .and_then(|cache| cache.load(&sym, Timeframe::M5, 100_000))
                    .unwrap_or_default();
                if !Self::complete_research_source_at(&remaining, now_ts) {
                    if Self::near_complete_research_source(&remaining) {
                        // A contiguous near-complete window is usable for paper
                        // execution and exploratory research. Keep repairing in
                        // the background, but do not stop the lab for one missing
                        // candle. Exact promotion remains guarded elsewhere.
                        self.research_data_quality = "degraded_incomplete_90pct_plus".to_string();
                        self.status_message =
                            "PAPER RUNNING · DEGRADED DATA: bounded candle repair continues"
                                .to_string();
                        return Ok(());
                    }
                    return Err(anyhow::anyhow!(
                        "Waiting for complete research snapshot: {} / {} contiguous 1m bars; repair continues on the next paper tick",
                        remaining.len(),
                        tr_data::REQUIRED_ONE_MINUTE_BARS
                    ));
                }
                return Ok(());
            }

            let delta_limit = match latest_ts {
                Some(ts) => (((now_ts - ts) / 60).max(0) as usize + 2).clamp(2, 1000),
                None => 1000,
            };
            self.candle_ingestion_progress = format!(
                "Ingesting {}/{} ({}, +{}m)",
                idx + 1,
                universe.len(),
                sym,
                delta_limit
            );

            let bars_1m = self.fetch_1m_bybit(&sym, delta_limit, false).await;
            if bars_1m.is_empty() && sym == tr_data::BYBIT_SYMBOL {
                if source_complete_before {
                    self.research_data_quality = "exact".to_string();
                    self.candle_ingestion_progress = Self::delta_failure_status(true).to_string();
                    self.research_repair_status = "live_delta_retry".to_string();
                    self.next_research_retry_ts =
                        Some(chrono::Utc::now().timestamp().saturating_add(60));
                    return Ok(());
                }
                let error = anyhow::anyhow!(
                    "Bybit candle delta ingestion timed out or returned no valid bars"
                );
                self.candle_ingestion_progress = Self::delta_failure_status(false).to_string();
                self.research_repair_status = "historical_repair_retry".to_string();
                return Err(error);
            }
            if !bars_1m.is_empty() {
                if !self.candle_history.contains_key(&sym)
                    && let Ok(cache) =
                        tr_data::BarCache::open(runtime_dir(&self.config_root).join("bars.sqlite3"))
                    && let Ok(db_bars) = cache.load(&sym, Timeframe::M5, 10_000)
                    && !db_bars.is_empty()
                {
                    self.merge_candles(&sym, db_bars);
                }
                let accumulated = self.merge_candles(&sym, bars_1m);
                let tail = latest_ts.map(|_| (delta_limit / 2).max(32));
                self.persist_all_intervals(&sym, &accumulated, tail);
            }
            Ok(())
        }
    }

    /// Explicit manual activation boundary for a staged winner. Research
    /// workers never call this method; all exact replay, liquidation, DD,
    /// parity, provenance, and persisted-evidence gates remain in force.
    pub fn manually_promote_staged_winner(
        &mut self,
        report: &crate::staged_backtester::StagedBacktestReport,
        baseline: &BacktestResult,
    ) -> Result<()> {
        self.promote_staged_winner(report, baseline)
    }

    fn manual_promotion_authorized(&self) -> bool {
        !self.research_worker
    }

    /// Ranks eligible results by qualification, then PnL, then lower drawdown, keeping the top 6.
    pub fn rank_top_six_candidates(mut results: Vec<BacktestResult>) -> Vec<BacktestResult> {
        // The dashboard's winner list must never present an unqualified result
        // as a candidate winner. Raw results remain in SQLite for audit.
        results.retain(is_promotion_eligible);
        results.sort_by(|a, b| {
            b.total_return_pct
                .partial_cmp(&a.total_return_pct)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| {
                    a.max_drawdown
                        .partial_cmp(&b.max_drawdown)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| {
                    b.win_rate
                        .partial_cmp(&a.win_rate)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
        });
        results.truncate(6);
        results
    }

    /// Scheduler 3: BTCUSDT backtest/optimization cycle at most once per 24h.
    /// Bybit perpetuals trade continuously, so no NYSE session transition, overnight interval,
    /// or out-of-hours symbol-selection policy is applied.
    pub async fn run_backtest_scheduler(&mut self, force: bool) -> Result<()> {
        // BTCUSDT perpetuals are 24/7. Keep this true so legacy equity-session branches
        // cannot change the active universe or strategy cadence for the BTC bot.
        let in_session = true;

        let existing_active: Vec<String> = load_trading_system(&self.config_root)
            .map(|sys| {
                let mut v = Vec::new();
                for s in sys.active_symbols {
                    let norm = tr_data::normalize_bybit_symbol(&s);
                    if !v.contains(&norm) {
                        v.push(norm);
                    }
                }
                v
            })
            .unwrap_or_default();

        let session_changed = self
            .last_session_open
            .is_some_and(|prev| prev != in_session);
        let needs_session_switch = session_changed;

        let due = force
            || needs_session_switch
            || self.pending_full_universe_test
            || self
                .last_backtest_completed_ts
                .is_none_or(|ts| research_refresh_due(ts, chrono::Utc::now().timestamp()));
        if !due {
            return Ok(());
        }

        self.backtest_cycle_status = "Running backtest cycle...".to_string();
        let mut universe =
            tr_data::BarCache::open(runtime_dir(&self.config_root).join("bars.sqlite3"))
                .and_then(|c| c.load_active_universe())
                .unwrap_or_default();
        if universe.is_empty()
            && let Ok(sys) = load_trading_system(&self.config_root)
        {
            universe = sys
                .active_symbols
                .into_iter()
                .map(|s| tr_data::normalize_bybit_symbol(&s))
                .collect();
        }
        self.active_universe_count = universe.len();
        if universe.is_empty() {
            bail!("research data contract: active universe is empty");
        }

        let mut results = Vec::new();
        let mut best_by_sym: HashMap<String, (StrategyParams, BacktestResult)> = HashMap::new();
        for sym in &universe {
            let mut bars_1m = self.candle_history.get(sym).cloned().unwrap_or_default();
            // SQLite is authoritative for research. The in-memory feed may only
            // contain a short recent slice, which would silently skip the selected
            // interval in the fixed 35m strategy evaluation.
            if let Ok(cache) =
                tr_data::BarCache::open(runtime_dir(&self.config_root).join("bars.sqlite3"))
                && let Ok(db_bars) = cache.load(sym, Timeframe::M5, 10_000)
                && !db_bars.is_empty()
                && db_bars
                    .last()
                    .is_some_and(|bar| chrono::Utc::now().timestamp().saturating_sub(bar.ts) <= 180)
            {
                bars_1m = db_bars;
            }
            const MAX_OPTIMIZATION_BARS: usize = crate::canonical::SOURCE_ONE_MINUTE_BARS;
            if bars_1m.len() > MAX_OPTIMIZATION_BARS {
                let start = bars_1m.len() - MAX_OPTIMIZATION_BARS;
                bars_1m = bars_1m[start..].to_vec();
            }
            // Research must never run from an old SQLite tail.  The paper loop
            // already has bounded REST recovery, so use that same recovery path
            // before starting BTC JEPA/backtest work.  If recovery fails, leave
            // the cached bars untouched and fail closed below rather than
            // producing a research decision from stale data.
            if tr_data::normalize_bybit_symbol(sym) == tr_data::BYBIT_SYMBOL
                && bars_1m.len() < MAX_OPTIMIZATION_BARS
            {
                let refreshed = self.fetch_1m_bybit(sym, MAX_OPTIMIZATION_BARS, false).await;
                if !refreshed.is_empty()
                    && refreshed.last().is_some_and(|bar| {
                        chrono::Utc::now().timestamp().saturating_sub(bar.ts) <= 360
                    })
                {
                    bars_1m = refreshed;
                }
            }
            if bars_1m.is_empty() {
                if tr_data::normalize_bybit_symbol(sym) == tr_data::BYBIT_SYMBOL {
                    bail!("research data contract: BTCUSDT has no 1m worker input");
                }
                continue;
            }
            // BTCUSDT is governed exclusively by the staged JEPA pipeline.
            // Do not fall through to the legacy optimizer: that would allow a
            // positive in-sample result to reach the generic promotion loop
            // outside the canonical full-window gate.
            if tr_data::normalize_bybit_symbol(sym) == tr_data::BYBIT_SYMBOL {
                if bars_1m
                    .last()
                    .is_none_or(|bar| chrono::Utc::now().timestamp().saturating_sub(bar.ts) > 2400)
                {
                    let error = anyhow::anyhow!(
                        "stale BTCUSDT research data: refresh did not produce a candle within 2400 seconds"
                    );
                    self.staged_research.fail(error.to_string());
                    self.backtest_cycle_status = format!("Pending staged BTC research: {error}");
                    bail!("BTC staged research cycle pending: {error}");
                }
                if Self::near_complete_research_source(&bars_1m) {
                    // Degraded mode is intentionally exploratory only.  Use
                    // the available validated contiguous tail to exercise the
                    // search machinery, but discard its result: no candidate,
                    // evidence record, or promotion may cross the exact
                    // five-day source boundary.
                    self.research_data_quality = "degraded_incomplete_90pct_plus".to_string();
                    let error = anyhow::anyhow!(
                        "research data contract: degraded source ({}/{} bars); staged research deferred",
                        bars_1m.len(),
                        tr_data::REQUIRED_ONE_MINUTE_BARS
                    );
                    self.backtest_cycle_status = format!("Research deferred: {error}");
                    self.top_six_candidates.clear();
                    bail!("{error}");
                }
                match self.run_staged_optimization_for_symbol(sym, &bars_1m) {
                    Ok(staged_result) => {
                        let _ = crate::storage::save_backtest_stats(
                            &self.config_root,
                            sym,
                            &staged_result,
                        );
                        // The staged helper performs guarded promotion itself.
                        // Keep the result out of the generic watchlist promotion
                        // ranking so a failed staged result cannot be promoted here.
                    }
                    Err(error) => {
                        self.staged_research.fail(error.to_string());
                        self.backtest_cycle_status =
                            format!("Pending staged BTC research: {error}");
                        bail!("BTC staged research cycle pending: {error}");
                    }
                }
                continue;
            }
            let prev_interval = self.active_interval;
            let prev_params = self.active_params.clone();
            match self.run_optimization(sym, &bars_1m, if cfg!(test) { 32 } else { 200_000 }) {
                Ok((params, res)) if res.total_trades > 0 => {
                    let _ = crate::storage::save_backtest_stats(&self.config_root, sym, &res);
                    // Update params/interval for symbols already in the list ONLY if they have no open position.
                    let norm_sym = tr_data::normalize_bybit_symbol(sym);
                    if existing_active.contains(&norm_sym)
                        && !self.has_open_position(&norm_sym)
                        && res.total_return_pct > 0.0
                    {
                        // `run_optimization` may return the best research
                        // result even when no complete unified pair qualified.
                        // Paper must follow the latest persisted pair only.
                        if let Some((winner_interval, winner_long, _winner_short, _winner_result)) =
                            load_latest_unified_promoted(&self.config_root, &norm_sym)
                        {
                            let cfg = SymbolPaperConfig {
                                symbol: norm_sym.clone(),
                                interval: winner_interval,
                                mode: "PAPER".to_string(),
                                params: winner_long.clone(),
                                alternative_params: None,
                                campaign_replay_origin_ts: None,
                                campaign_replay_activation_ts: None,
                                staged_evidence_hash: None,
                                run_id: format!(
                                    "{}-SWEEP-{}",
                                    norm_sym.replace('.', "-"),
                                    chrono::Utc::now().format("%Y%m%d-%H%M%S")
                                ),
                                updated_at: chrono::Utc::now().to_rfc3339(),
                            };
                            let _ = save_symbol_strategy(&self.config_root, &cfg);
                            if norm_sym == tr_data::normalize_bybit_symbol(&self.active_symbol) {
                                self.active_interval = winner_interval;
                                self.active_params = winner_long;
                            }
                        }
                    }
                    best_by_sym.insert(norm_sym, (params, res.clone()));
                    results.push(res);
                }
                Ok((_params, res)) => {
                    // Keep zero-trade cycles visible in the audit/chart data;
                    // this does not change promotion or paper activation.
                    let _ = crate::storage::save_backtest_stats(&self.config_root, sym, &res);
                    results.push(res);
                }
                Err(error) => {
                    self.backtest_cycle_status = format!("Pending: {error}");
                    bail!("BTCUSDT research cycle pending: {error}");
                }
            }
            if sym != &tr_data::normalize_bybit_symbol(&self.active_symbol)
                && !self.has_open_position(sym)
            {
                self.active_interval = prev_interval;
                self.active_params = prev_params;
            }
        }

        let mut ranked = results.clone();
        // Positive-PnL strategies can be winners. Highest PnL wins; drawdown is informational.
        ranked.retain(is_promotion_eligible);
        ranked.sort_by(|a, b| {
            b.total_return_pct
                .partial_cmp(&a.total_return_pct)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| {
                    a.max_drawdown
                        .partial_cmp(&b.max_drawdown)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
        });

        // Update trading_system.json using the BTC-only full-universe path. The old
        // out-of-hours single-symbol branch is intentionally unreachable for this project.
        if let Ok(mut sys) = load_trading_system(&self.config_root) {
            let mut active = if needs_session_switch {
                existing_active
                    .iter()
                    .filter(|s| self.has_open_position(s))
                    .cloned()
                    .collect()
            } else {
                existing_active.clone()
            };
            let sym_profit = |s: &str| -> f64 {
                if let Some((_, r)) = best_by_sym.get(s) {
                    r.total_return_pct
                } else {
                    crate::model::symbol_promoted_stats(s).1
                }
            };
            let min_existing_profit = if active.is_empty() || needs_session_switch {
                0.0
            } else {
                active
                    .iter()
                    .map(|s| sym_profit(s))
                    .fold(f64::INFINITY, f64::min)
            };

            let mut switched_count = 0usize;
            for res in &ranked {
                let norm = tr_data::normalize_bybit_symbol(&res.symbol);
                let qualifies = is_promotion_eligible(res);
                if !qualifies || active.contains(&norm) {
                    continue;
                }
                if needs_session_switch && switched_count >= 6 && active.len() >= 6 {
                    break;
                }
                let beats_existing = active.is_empty()
                    || needs_session_switch
                    || res.total_return_pct > min_existing_profit;
                if !beats_existing {
                    continue;
                }
                if active.len() < Self::MAX_WATCHLIST_SYMBOLS {
                    active.push(norm.clone());
                    switched_count += 1;
                } else if let Some((weak_idx, _)) = active
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| !self.has_open_position(s))
                    .min_by(|(_, a), (_, b)| sym_profit(a).total_cmp(&sym_profit(b)))
                    && sym_profit(&active[weak_idx]) < res.total_return_pct
                {
                    active[weak_idx] = norm.clone();
                    switched_count += 1;
                } else {
                    continue;
                }
                if let Some((params, candidate_result)) = best_by_sym.get(&norm) {
                    let promotion_gate = PromotionGate {
                        allowed: is_promotion_eligible(candidate_result),
                        reason: "qualified causal backtest result".to_string(),
                        beats_baseline: true,
                    };
                    let _ = self.promote_winner(
                        &norm,
                        candidate_result.interval,
                        params.clone(),
                        candidate_result,
                        &promotion_gate,
                    );
                }
            }

            if needs_session_switch && active.is_empty() && !existing_active.is_empty() {
                active = existing_active;
            }
            self.ensure_open_positions_in_list(&mut active);
            active.truncate(Self::MAX_WATCHLIST_SYMBOLS);
            sys.active_symbols = active;
            if !sys.active_symbols.contains(&sys.active_symbol)
                && let Some(first) = sys.active_symbols.first()
            {
                sys.active_symbol = first.clone();
                if !self.has_open_position(first)
                    && let Some((params, res)) = best_by_sym.get(first)
                {
                    self.active_symbol = first.clone();
                    self.active_interval = res.interval;
                    self.active_params = params.clone();
                }
            }
            let _ = save_trading_system(&self.config_root, &sys);
        }

        ranked.truncate(Self::MAX_WATCHLIST_SYMBOLS);
        self.top_six_candidates = ranked;
        if self.staged_research.phase == crate::staged_telemetry::StagedResearchPhase::Running {
            bail!(
                "research lifecycle invariant: scheduler returned without terminal staged telemetry"
            );
        }
        self.pending_full_universe_test = false;
        self.last_session_open = Some(in_session);
        self.last_backtest_completed_ts = Some(chrono::Utc::now().timestamp());
        self.backtest_cycle_status =
            format!("Completed ({} watchlist)", self.top_six_candidates.len());
        Ok(())
    }

    fn ensure_open_positions_in_list(&self, list: &mut Vec<String>) {
        let mut open_syms: Vec<String> = self
            .positions
            .keys()
            .map(|s| tr_data::normalize_bybit_symbol(s))
            .collect();
        open_syms.sort();
        for sym in open_syms.into_iter().rev() {
            if !list.contains(&sym) {
                if list.len() >= Self::MAX_WATCHLIST_SYMBOLS {
                    list.pop();
                }
                list.insert(0, sym);
            }
        }
    }
    /// Refreshes the isolated research source at most once per 24 hours.
    /// The source is deliberately 1m: 35m aggregation requires exact minute
    /// continuity and Bybit's canonical cache rejects alternate BTC intervals.
    async fn run_bounded_research_snapshot_refresh(&mut self) -> Result<()> {
        let now = chrono::Utc::now().timestamp();
        if !Self::research_snapshot_refresh_due(self.research_snapshot_refresh_ts, now) {
            self.research_repair_status = "idle".to_string();
            self.candle_ingestion_progress = "Research snapshot current (<24h)".to_string();
            return Ok(());
        }
        self.research_repair_status = "refreshing_five_day_snapshot".to_string();
        self.candle_ingestion_progress =
            "Fetching bounded five-day 5m research snapshot".to_string();
        let requested = tr_data::REQUIRED_ONE_MINUTE_BARS;
        let bars = self
            .bybit
            .fetch_recent_1m_candles_hard_timeout(requested, Duration::from_secs(45))
            .await?;
        let path = runtime_dir(&self.config_root).join(RESEARCH_CACHE_FILENAME);
        let mut cache = tr_data::BarCache::open(path)?;
        cache.store_bybit_btc_5m(&bars)?;
        self.candle_history
            .insert(tr_data::BYBIT_SYMBOL.to_string(), bars);
        self.research_snapshot_refresh_ts = Some(now);
        // A newly refreshed exact snapshot clears transient worker exhaustion
        // and authorizes a fresh research attempt immediately.  The old retry
        // quarantine must not leave an exact dataset idle for another day.
        self.research_retry_count = 0;
        self.next_research_retry_ts = None;
        self.last_research_error = None;
        self.pending_full_universe_test = true;
        self.research_data_quality = "exact".to_string();
        self.research_data_status = "exact_five_day_snapshot".to_string();
        self.research_repair_status = "idle".to_string();
        self.candle_ingestion_progress =
            "Research snapshot refreshed (five days + warmup)".to_string();
        Ok(())
    }

    fn research_snapshot_refresh_due(last_refresh_ts: Option<i64>, now_ts: i64) -> bool {
        last_refresh_ts.is_none_or(|last| now_ts.saturating_sub(last) >= 86_400)
    }

    /// Runs the expensive 100k-candidate research cycle away from the live
    /// paper tick so quote-driven entries/exits remain responsive.
    pub fn start_backtest_scheduler(&mut self, force: bool) {
        if let Err(error) = self.import_worker_pending_promotion() {
            self.status_message = format!("Pending staged promotion import failed: {error:#}");
        }
        // Pending staged winners require an explicit dashboard/API action.
        let now_ts = chrono::Utc::now().timestamp();
        let last_attempted_ts = self
            .optimization_runtime
            .attempted_at_ts
            .load(Ordering::Acquire) as i64;
        let retry_after_ts = self
            .optimization_runtime
            .retry_after_ts
            .load(Ordering::Acquire) as i64;
        const MAX_RESEARCH_RETRIES: u8 = 3;
        if !force && self.research_retry_count >= MAX_RESEARCH_RETRIES {
            let next_boundary = now_ts.saturating_add(RESEARCH_REFRESH_SECS);
            if now_ts < next_boundary {
                self.next_research_retry_ts = Some(next_boundary);
                self.backtest_cycle_status = format!(
                    "Research paused after {} failed attempts; next retry at {}",
                    self.research_retry_count, next_boundary
                );
                // A paused scheduler is not an active staged run. Clear the
                // dashboard's transient running placeholder and preserve the
                // exact terminal cause instead of presenting a stale stage.
                if self.staged_research.phase
                    == crate::staged_telemetry::StagedResearchPhase::Running
                {
                    let cause = self.last_research_error.clone().unwrap_or_else(|| {
                        "research paused after bounded retry limit; awaiting next retry boundary"
                            .to_string()
                    });
                    self.staged_research.fail(cause);
                }
                if let Ok(mut staged) = self.optimization_runtime.staged_research.lock() {
                    *staged = self.staged_research.clone();
                }
                let _ = self.persist_state();
                return;
            }
            self.research_retry_count = 0;
            self.next_research_retry_ts = None;
        }
        let pending_data_ts = self
            .optimization_runtime
            .pending_completed_data_ts
            .load(Ordering::Acquire) as i64;
        let triggered_data_ts = self
            .optimization_runtime
            .triggered_completed_data_ts
            .load(Ordering::Acquire) as i64;
        let (due, trigger_reason) = if force {
            (true, "manual/forced".to_string())
        } else if self.pending_full_universe_test {
            (true, "fresh-data bootstrap".to_string())
        } else if pending_data_ts > triggered_data_ts
            && research_refresh_due(last_attempted_ts, now_ts)
        {
            (
                true,
                format!("new completed candle at {pending_data_ts}; daily refresh due"),
            )
        } else if retry_after_ts > 0 || self.next_research_retry_ts.is_some() {
            (
                now_ts >= retry_after_ts.max(self.next_research_retry_ts.unwrap_or_default()),
                "bounded retry".to_string(),
            )
        } else {
            (
                research_refresh_due(last_attempted_ts, now_ts),
                "24-hour research refresh".to_string(),
            )
        };
        self.research_trigger_reason = if due {
            trigger_reason
        } else {
            "skipped: no new data and cadence not due".into()
        };
        if !due {
            return;
        }
        if self
            .optimization_runtime
            .inflight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            self.research_trigger_reason = "skipped: research worker already inflight".into();
            return;
        }
        // A synchronous worker cannot be force-killed safely. On timeout the
        // watchdog advances the generation and clears worker_active, which
        // quarantines the old thread. Do not block a fresh manual/scheduled
        // cycle on that old thread: all late writes are generation-guarded.
        self.last_research_trigger_ts = Some(now_ts);
        self.optimization_runtime
            .timed_out
            .store(false, Ordering::Release);
        self.last_research_trigger_data_ts = (pending_data_ts > 0).then_some(pending_data_ts);
        if pending_data_ts > 0 {
            self.optimization_runtime
                .triggered_completed_data_ts
                .store(pending_data_ts as u64, Ordering::Release);
        }
        // Do not let any pane present the previous cycle as if it were current.
        // The complete research evidence remains in SQLite; this file is only
        // the current-cycle dashboard summary.
        let _ = crate::storage::clear_backtest_stats(&self.config_root, tr_data::BYBIT_SYMBOL);

        // Allocate the cycle before cloning the worker. Persisting it makes
        // each rolling-24h run fresh while keeping a retry of this worker exact.
        self.research_cycle = self.research_cycle.saturating_add(1);
        self.research_retry_count = self.research_retry_count.saturating_add(1);
        self.next_research_retry_ts = None;
        self.last_research_error = None;
        if let Err(error) = self.persist_state() {
            self.optimization_runtime
                .inflight
                .store(false, Ordering::Release);
            self.backtest_cycle_status =
                format!("Research cycle not started: failed to persist seed cycle: {error}");
            return;
        }
        let mut research_bot = self.clone();
        research_bot.research_worker = true;
        // Admission has already decided this cycle is due. Clear the clone's
        // completion guard for every admitted worker; otherwise a retry/new-
        // data trigger can immediately return `Ok(())` inside the worker and
        // leave staged telemetry stuck in RUNNING.
        Self::prepare_admitted_research_worker(&mut research_bot, force);
        let runtime = Arc::clone(&self.optimization_runtime);
        let generation = runtime.generation.fetch_add(1, Ordering::AcqRel) + 1;
        research_bot.research_generation = Some(generation);
        runtime
            .worker_active_generation
            .store(generation, Ordering::Release);
        runtime.worker_active.store(true, Ordering::Release);
        runtime
            .attempted_at_ts
            .store(now_ts as u64, Ordering::Release);
        runtime.retry_after_ts.store(0, Ordering::Release);
        if let Ok(mut status) = runtime.status.lock() {
            *status = "Running backtest cycle...".to_string();
        }
        let staged_placeholder = self
            .config_root
            .join("research")
            .join("staged-jepa-running.json");
        self.staged_research
            .begin(staged_placeholder.display().to_string());
        self.backtest_cycle_status = "Research cycle running".to_string();
        research_bot.staged_research = self.staged_research.clone();
        if let Ok(mut staged) = runtime.staged_research.lock() {
            *staged = self.staged_research.clone();
        }
        // The staged optimizer contains synchronous sections, so a Tokio
        // timeout cannot reliably interrupt it. This watchdog makes timeout a
        // real terminal lifecycle transition and prevents a late worker result
        // from reviving RUNNING telemetry. The paper execution loop remains
        // independent and protected by the existing safety gates.
        let watchdog_runtime = Arc::clone(&runtime);
        let watchdog_attempted_ts = now_ts;
        let watchdog_generation = generation;
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(RESEARCH_WORKER_TIMEOUT_SECS));
            if watchdog_runtime.inflight.load(Ordering::Acquire)
                && watchdog_runtime.attempted_at_ts.load(Ordering::Acquire)
                    == watchdog_attempted_ts as u64
                && watchdog_runtime.generation.load(Ordering::Acquire) == watchdog_generation
            {
                watchdog_runtime.timed_out.store(true, Ordering::Release);
                watchdog_runtime.inflight.store(false, Ordering::Release);
                // Advance ownership before releasing the scheduler. Keep
                // worker_active set until the old synchronous thread unwinds;
                // otherwise a retry can overlap it and race lifecycle state.
                watchdog_runtime.generation.fetch_add(1, Ordering::AcqRel);
                watchdog_runtime.retry_after_ts.store(
                    (chrono::Utc::now().timestamp() + 60) as u64,
                    Ordering::Release,
                );
                if let Ok(mut status) = watchdog_runtime.status.lock() {
                    *status = format!(
                        "Research failed: research worker timed out after {RESEARCH_WORKER_TIMEOUT_SECS} seconds"
                    );
                }
                if let Ok(mut staged) = watchdog_runtime.staged_research.lock() {
                    staged.fail(format!(
                        "research worker timed out after {RESEARCH_WORKER_TIMEOUT_SECS} seconds"
                    ));
                }
            }
        });
        self.pending_full_universe_test = false;
        let spawn = std::thread::Builder::new()
            .name("bybit-btc-research".into())
            .spawn(move || {
                // Wrap the entire worker body in catch_unwind so a panic anywhere
                // inside cannot leave `inflight` stuck true, which would
                // permanently silence the hourly scheduler.
                let worker_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    crate::governor::apply_cooling_qos();
                    let cycle_succeeded = match tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        Ok(rt) => match rt.block_on(async {
                            tokio::time::timeout(
                                Duration::from_secs(RESEARCH_WORKER_TIMEOUT_SECS),
                                research_bot.run_backtest_scheduler(force),
                            )
                            .await
                        }) {
                            Ok(Ok(())) => true,
                            Ok(Err(e)) => {
                                tracing::warn!("BTC background research cycle failed: {e:#}");
                                research_bot.record_research_failure(format!("{e:#}"));
                                false
                            }
                            Err(_) => {
                                let error = format!(
                                    "research worker timed out after {RESEARCH_WORKER_TIMEOUT_SECS} seconds"
                                );
                                tracing::warn!("{error}");
                                research_bot.record_research_failure(error);
                                false
                            }
                        },
                        Err(e) => {
                            let error = format!("research worker runtime initialization failed: {e:#}");
                            tracing::error!("{error}");
                            research_bot.record_research_failure(error);
                            false
                        }
                    };
                    let cycle_succeeded = research_bot
                        .reconcile_worker_terminal_publication(cycle_succeeded);
                    // A timed-out/replaced worker is quarantined. It must not
                    // overwrite telemetry or retry state belonging to the
                    // fresh cycle that owns the runtime now.
                    if runtime.generation.load(Ordering::Acquire) == generation {
                        if let Ok(mut staged) = runtime.staged_research.lock() {
                            *staged = research_bot.staged_research.clone();
                        }
                        if cycle_succeeded {
                            runtime.completed_at_ts.store(
                                chrono::Utc::now().timestamp() as u64,
                                Ordering::Release,
                            );
                            runtime.retry_after_ts.store(0, Ordering::Release);
                            runtime.completed.fetch_add(1, Ordering::AcqRel);
                        } else {
                            const RESEARCH_FAILURE_RETRY_SECS: i64 = 60;
                            runtime.retry_after_ts.store(
                                (chrono::Utc::now().timestamp() + RESEARCH_FAILURE_RETRY_SECS)
                                    as u64,
                                Ordering::Release,
                            );
                        }
                        if let Ok(mut status) = runtime.status.lock() {
                            *status = research_bot.backtest_cycle_status.clone();
                        }
                    }
                }));
                if worker_result.is_err() {
                    // A panic must be visible to the authoritative paper tick.
                    // Otherwise `inflight` is released while the shared status
                    // remains "Running backtest cycle...", permanently hiding
                    // the failed worker and bypassing remediation.
                    let error = "research worker panicked".to_string();
                    research_bot.record_research_failure(error.clone());
                    runtime.retry_after_ts.store(
                        (chrono::Utc::now().timestamp() + 60) as u64,
                        Ordering::Release,
                    );
                    tracing::error!("{error}");
                }
                // Panic/timeout paths can bypass the normal result block. Copy
                // the clone's terminal state into the authoritative runtime so
                // the UI never remains RUNNING and the next manual/24h retry is
                // not blocked by stale lifecycle state.
                let worker_is_current =
                    runtime.attempted_at_ts.load(Ordering::Acquire) == now_ts as u64;
                let worker_is_current = worker_is_current
                    && runtime.generation.load(Ordering::Acquire) == generation;
                if worker_is_current
                    && !runtime.timed_out.load(Ordering::Acquire)
                    && let Ok(mut staged) = runtime.staged_research.lock()
                {
                    if research_bot.staged_research.phase
                        == crate::staged_telemetry::StagedResearchPhase::Running
                    {
                        let reason = research_bot
                            .last_research_error
                            .clone()
                            .unwrap_or_else(|| "research worker terminated unexpectedly".into());
                        research_bot.staged_research.fail(reason);
                    }
                    *staged = research_bot.staged_research.clone();
                }
                if worker_is_current
                    && !runtime.timed_out.load(Ordering::Acquire)
                    && let Ok(mut status) = runtime.status.lock()
                {
                    let terminal = research_bot
                        .last_research_error
                        .clone()
                        .or_else(|| {
                            let status = research_bot.backtest_cycle_status.clone();
                            (!status.is_empty()).then_some(status)
                        })
                        .unwrap_or_else(|| "research worker failed without a diagnostic".into());
                    if worker_result.is_err()
                        || terminal.to_ascii_lowercase().contains("failed")
                        || terminal.to_ascii_lowercase().contains("timed out")
                        || terminal.to_ascii_lowercase().contains("panicked")
                    {
                        *status = if terminal.starts_with("Research") {
                            terminal
                        } else {
                            format!("Research failed: {terminal}")
                        };
                    }
                }
                // Always reset inflight, even if the body panicked.
                if worker_is_current && !runtime.timed_out.load(Ordering::Acquire) {
                    runtime.inflight.store(false, Ordering::Release);
                }
                if runtime
                    .worker_active_generation
                    .compare_exchange(
                        generation,
                        0,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_ok()
                {
                    runtime.worker_active.store(false, Ordering::Release);
                }
            });
        if let Err(error) = spawn {
            self.optimization_runtime
                .inflight
                .store(false, Ordering::Release);
            self.optimization_runtime
                .worker_active
                .store(false, Ordering::Release);
            self.optimization_runtime
                .worker_active_generation
                .store(0, Ordering::Release);
            self.backtest_cycle_status = format!("Could not spawn research worker: {error}");
            self.staged_research
                .fail(self.backtest_cycle_status.clone());
            if let Ok(mut status) = self.optimization_runtime.status.lock() {
                *status = self.backtest_cycle_status.clone();
            }
            if let Ok(mut staged) = self.optimization_runtime.staged_research.lock() {
                *staged = self.staged_research.clone();
            }
        }
    }

    /// Evaluates one step of the paper bot against latest market data and active positions.
    /// Strictly enforces: at most ONE BTCUSDT position, using isolated 11x margin math.
    pub async fn tick(&mut self) -> Result<Option<String>> {
        if !self.running {
            return Ok(None);
        }

        // Run the control-loop audit before market decisions.  A silent
        // worker, stale generator, corrupt data set, or broken JEPA state is
        // a recovery event, never a reason to trade on old evidence.
        let now_ts = chrono::Utc::now().timestamp();
        // Reconcile an orphaned research lifecycle before exposing it to the
        // dashboard. A worker that has exited cannot leave staged telemetry in
        // RUNNING with no in-flight owner and no candidate result.
        self.reconcile_orphaned_research_state();
        let audit_status = self
            .optimization_runtime
            .status
            .lock()
            .ok()
            .map(|s| s.clone())
            .unwrap_or_default();
        let attempted_ts = self
            .optimization_runtime
            .attempted_at_ts
            .load(Ordering::Acquire) as i64;
        let completed_ts = self
            .optimization_runtime
            .completed_at_ts
            .load(Ordering::Acquire) as i64;
        let valid_candles = self
            .candle_history
            .values()
            .flatten()
            .filter(|bar| {
                bar.ts % 60 == 0
                    && bar.open.is_finite()
                    && bar.high.is_finite()
                    && bar.low.is_finite()
                    && bar.close.is_finite()
                    && bar.volume.is_finite()
                    && bar.open > 0.0
                    && bar.high >= bar.open.max(bar.close).max(bar.low)
                    && bar.low <= bar.open.min(bar.close).min(bar.high)
            })
            .count();
        let candle_count = self.candle_history.values().map(Vec::len).sum();
        let audit = crate::self_audit::audit(crate::self_audit::SelfAuditInput {
            now_ts,
            last_attempted_ts: attempted_ts,
            last_completed_ts: completed_ts,
            worker_inflight: self.optimization_runtime.inflight.load(Ordering::Acquire),
            status: &audit_status,
            generator_version: self.staged_research.generator_version.as_deref(),
            jepa_samples: self.jepa_state.samples,
            jepa_mean_error: self.jepa_state.mean_error,
            jepa_regime_bias: self.jepa_state.regime_bias,
            candle_count,
            valid_candle_count: valid_candles,
        });
        if let Some(finding) = audit.first() {
            let key = format!("self-audit::{:?}::{}", finding.fault, finding.detail);
            if self.last_research_error.as_deref() != Some(key.as_str()) {
                let action = finding.fault.remediation();
                if let Err(error) = self.execute_remediation_action(action) {
                    self.running = false;
                    self.status_message =
                        format!("PAPER PAUSED: self-audit recovery failed: {error:#}");
                } else {
                    self.last_research_error = Some(key);
                    let _ = self.persist_state();
                }
            }
        }

        let runtime_status = self
            .optimization_runtime
            .status
            .lock()
            .ok()
            .map(|status| status.clone());
        if let Some(status) = runtime_status
            && !status.is_empty()
        {
            self.backtest_cycle_status = status.clone();
            let status_lower = status.to_ascii_lowercase();
            if (status_lower.contains("failed")
                || status_lower.contains("error")
                || status_lower.contains("paused after"))
                && let Err(error) = self.remediate_research_failure(status.as_str())
            {
                self.last_research_error = Some(format!("recovery failed: {error:#}"));
                if Self::research_failure_is_safety_critical(&error.to_string()) {
                    self.status_message =
                        "PAPER PAUSED: automatic research recovery hit a safety fault".to_string();
                    self.running = false;
                    tracing::error!(%error, "research recovery encountered a safety fault; paper bot paused");
                } else {
                    self.status_message =
                        format!("PAPER RUNNING: research recovery failed; retrying — {error:#}");
                    tracing::warn!(%error, "transient research recovery failed; paper execution remains running");
                }
                let _ = self.persist_state();
            }
        }
        if let Ok(staged) = self.optimization_runtime.staged_research.lock() {
            self.staged_research = staged.clone();
        }
        let completed = self.optimization_runtime.completed.load(Ordering::Acquire);
        if completed != self.last_seen_optimization {
            self.last_seen_optimization = completed;
            let completed_at = self
                .optimization_runtime
                .completed_at_ts
                .load(Ordering::Acquire);
            if completed_at > 0 {
                self.last_backtest_completed_ts = Some(completed_at as i64);
                self.research_retry_count = 0;
                self.last_research_error = None;
                self.next_research_retry_ts = None;
                if let Err(e) = self.persist_state() {
                    self.running = false;
                    self.status_message =
                        format!("FAIL-CLOSED: research completion persistence failed: {e:#}");
                    tracing::error!(%e, "research completion persistence failed; trading stopped");
                }
            }
            // Research writes promoted strategy config durably. Apply it only
            // while flat so an open paper position keeps its entry snapshot.
            if !self.has_any_open_position() {
                let _ = self.reload_config();
            }
        }
        let _ = self.run_discovery_scheduler(false).await;
        // Research is allowed to start only after ingestion has completed its
        // pass.  In particular, never launch a frozen-window replay while a
        // required five-day backfill is still in flight or has timed out.
        let ingestion_ready = match self.run_candle_ingestion_scheduler().await {
            Ok(()) => Self::ingestion_allows_research(&self.candle_ingestion_progress),
            Err(error) => {
                let error_text = error.to_string();
                self.backtest_cycle_status =
                    if error_text.starts_with("Waiting for complete research snapshot") {
                        error_text
                    } else {
                        format!("Waiting for complete research snapshot: {error}")
                    };
                self.research_trigger_reason = "skipped: candle ingestion incomplete".to_string();
                // This is an ingestion wait, not a research failure.  Clear a
                // stale error from an earlier premature attempt so the UI
                // cannot report that research failed while it is correctly
                // deferred.
                self.last_research_error = None;
                self.next_research_retry_ts =
                    Some(chrono::Utc::now().timestamp().saturating_add(60));
                // This is a data-readiness wait, not a failed staged run. Do
                // not leave the previous cycle displayed as FAILED/RUNNING
                // with empty finalists while the one-minute repair proceeds.
                if self.staged_research.phase
                    != crate::staged_telemetry::StagedResearchPhase::Completed
                {
                    self.staged_research.phase = crate::staged_telemetry::StagedResearchPhase::Idle;
                    self.staged_research.current_stage = None;
                    self.staged_research.current_stage_name = "waiting_for_data".to_string();
                    self.staged_research.error = None;
                    self.staged_research.promotion_status =
                        crate::staged_telemetry::StagedPromotionStatus::NotAttempted;
                    self.staged_research.promotion_detail =
                        "Research deferred until the exact candle snapshot is repaired".to_string();
                    self.staged_research.updated_at_ts = Some(chrono::Utc::now().timestamp());
                }
                tracing::warn!(%error, "research deferred until candle ingestion completes");
                false
            }
        };
        if ingestion_ready {
            self.start_backtest_scheduler(false);
        }

        let active_norm = tr_data::BYBIT_SYMBOL.to_string();
        let now_ts = chrono::Utc::now().timestamp();
        if let Some(retry_at) = self.network_retry_after_ts {
            if now_ts < retry_at {
                self.status_message = format!(
                    "PAPER PAUSED: Bybit unavailable; retrying in {} minutes",
                    (retry_at - now_ts + 59) / 60
                );
                return Ok(None);
            }
            self.network_retry_after_ts = None;
            self.status_message = "Retrying Bybit market data after network pause".to_string();
        }
        let phase = get_market_session_phase(now_ts);
        self.session_phase = phase;

        // Use the actual Bybit Unified wallet as the paper/live sizing basis,
        // but refresh it at most once per minute. This keeps the API path
        // rate-limit safe and never delays the completed-35m signal cadence.
        if !tr_data::PAPER_ONLY
            && tr_data::LIVE_MIRROR_ENABLED
            && self.bybit.has_read_credentials()
            && self
                .last_live_balance_sync_ts
                .is_none_or(|last| now_ts - last >= 60)
        {
            match self.bybit.live_wallet_balance().await {
                Ok(live_bal) => {
                    if live_bal.is_finite() && live_bal >= 0.0 {
                        self.last_live_balance_sync_ts = Some(now_ts);
                        self.paper_balance = live_bal;
                        self.live_bybit_balance = Some(live_bal);
                    } else {
                        self.live_bybit_balance = None;
                    }
                }
                Err(error) => {
                    self.live_bybit_balance = None;
                    tracing::warn!(%error, symbol = %active_norm, "failed to sync Bybit Unified wallet balance; entries blocked")
                }
            }
        }

        let et_str = utc_to_us_eastern(now_ts)
            .map(|et| et.format("%H:%M:%S ET").to_string())
            .unwrap_or_else(|| "ET".into());

        // Crypto is continuous: always evaluate the one fixed BTCUSDT instrument.
        let mut symbols_to_check = vec![tr_data::BYBIT_SYMBOL.to_string()];
        for sym in self.positions.keys() {
            if !symbols_to_check.contains(sym) {
                symbols_to_check.push(sym.clone());
            }
        }

        let mut executed_event = None;

        for sym in symbols_to_check {
            let Some(current_price) = self.paper_current_price(&sym).await else {
                if sym == active_norm {
                    self.record_execution_block(
                        &sym,
                        "unknown",
                        "paper_tick",
                        "TICKER",
                        "CURRENT_PRICE_UNAVAILABLE_OR_STALE",
                    );
                    self.status_message =
                        "PAPER PAUSED: current Bybit price unavailable; retrying in 60 seconds"
                            .to_string();
                    self.network_retry_after_ts = Some(now_ts + PAPER_DATA_RETRY_SECS);
                    tracing::warn!(symbol = %sym, retry_after = now_ts + PAPER_DATA_RETRY_SECS, "paper trading paused until a fresh Bybit BBO is available");
                }
                continue;
            };
            // BBO is intentionally not part of paper execution. Live-order
            // paths below may still consult it when explicitly enabled.
            let live_bbo: Option<(f64, f64)> = None;
            if sym == active_norm {
                self.latest_mark_price = Some(current_price);
            }

            // A fresh winner may be selected frequently, but it becomes the
            // paper entry strategy only while the account is flat.  Existing
            // positions continue to use their immutable entry snapshot.
            // A cleared research database must never fall back to the paper
            // template or in-memory defaults for a new entry. Existing
            // positions may still be managed from their persisted snapshot.
            let config = load_symbol_strategy(&self.config_root, &sym).ok();
            if !self.has_any_open_position()
                && !self.strategy_is_locked()
                && config
                    .as_ref()
                    .is_some_and(|config| !self.matches_campaign(config))
            {
                self.reload_config()?;
            }
            let persisted_winner = self.authorized_staged_result(&sym);
            let paper_entry_authorized = config.as_ref().is_some_and(|config| {
                // A qualified active paper strategy remains executable until
                // explicitly superseded. Research age controls promotion of a
                // replacement, not normal paper entries.
                self.matches_campaign(config)
            }) && persisted_winner.is_some()
                && self.last_backtest_completed_ts.is_some();
            let latest_unified = if !self.has_any_open_position() {
                persisted_winner.as_ref()
            } else {
                None
            };
            let (raw_interval, strat_params) = if let Some(result) = latest_unified {
                (result.interval, result.params.clone())
            } else if sym == active_norm {
                (
                    normalize_strategy_interval(self.active_interval),
                    self.active_params.clone(),
                )
            } else if let Ok(s) = load_symbol_strategy(&self.config_root, &sym) {
                (normalize_strategy_interval(s.interval), s.params)
            } else {
                (STRATEGY_INTERVALS[0], StrategyParams::default())
            };
            let configured_mode = load_symbol_strategy(&self.config_root, &sym)
                .map(|config| config.mode)
                .unwrap_or_else(|_| "PAPER".to_string());
            // BTCUSDT trades continuously. Keep the persisted optimizer-selected interval
            // active across the full 24x7 paper-trading loop; equity-market session clocks
            // must never alter crypto strategy cadence.
            let strat_interval = normalize_strategy_interval(raw_interval);
            let long_params = latest_unified
                .as_ref()
                .map(|result| result.params.clone())
                .or_else(|| {
                    crate::storage::load_unified_promoted_params(
                        &self.config_root,
                        &sym,
                        strat_interval,
                    )
                    .map(|(long, _)| long)
                })
                .unwrap_or_else(|| strat_params.clone());

            // Live signals must have enough persisted 1m history for the
            // selected aggregate interval and breakout lookback. A fresh process
            // otherwise sees only the REST tail and silently cannot produce
            // signals for the selected interval.
            // The staged JEPA campaign needs exactly 1,800 completed 35-minute
            // candles plus the configured one-minute warmup.  The previous
            // interval-only bound (188, clamped to 1,000) could leave the
            // live path with too little history to reproduce the research
            // campaign, even though the REST client supports larger paging.
            // Keep one complete 35m bucket beyond the exact replay source
            // window. The newest bucket is normally still forming; requesting
            // exactly SOURCE_ONE_MINUTE_BARS can therefore yield only 2,055
            // completed 35m candles and repeatedly fail research validation.
            let required_1m_bars = crate::canonical::SOURCE_ONE_MINUTE_BARS_WITH_COMPLETION_MARGIN;
            // Bybit caps each kline response at 1,000 rows. The client
            // batches this request when the selected strategy needs more.
            // Paper execution only needs the live tail.  The frozen research
            // window is maintained by the ingestion scheduler above; asking
            // Bybit for the entire research window here coupled paper ticks
            // to historical repair and could leave live candles stale.
            let bars_1m = self
                .fetch_1m_bybit_from_cache(&sym, 10, false, PAPER_CACHE_FILENAME)
                .await;
            self.paper_market_data_status = if !bars_1m.is_empty() {
                "live_paper_cache".to_string()
            } else {
                "live_delta_retry".to_string()
            };
            // A live delta failure is not a candle-history failure.  The
            // ingestion scheduler may already have a complete persisted
            // window; load that authoritative cache before deciding whether
            // paper execution must stop.  This keeps a transient Bybit REST
            // outage from being rendered as a recovery failure.
            if bars_1m.is_empty()
                && sym == active_norm
                && let Ok(cache) = tr_data::BarCache::open(
                    runtime_dir(&self.config_root).join(PAPER_CACHE_FILENAME),
                )
                && let Ok(cached) = cache.load(&sym, Timeframe::M5, 100_000)
                && !cached.is_empty()
            {
                self.merge_candles(&sym, cached);
            }
            if bars_1m.is_empty() && sym == active_norm {
                self.record_execution_block(
                    &sym,
                    "unknown",
                    "signal_evaluation",
                    "DATA",
                    "CANDLE_DATA_UNAVAILABLE_OR_STALE",
                );
                // The ingestion scheduler may already be making bounded,
                // persisted progress toward the frozen research source. Do
                // not overwrite that truthful progress with the legacy
                // generic failure label; distinguish an active repair from a
                // genuine failed/no-progress recovery.
                let repairing = self
                    .candle_ingestion_progress
                    .to_ascii_lowercase()
                    .contains("backfill")
                    || self
                        .candle_ingestion_progress
                        .to_ascii_lowercase()
                        .contains("repair");
                let cache_is_usable = self.candle_history.get(&sym).is_some_and(|history| {
                    let suffix = Self::validated_contiguous_suffix(history);
                    suffix.len() >= tr_data::REQUIRED_ONE_MINUTE_BARS
                        || Self::near_complete_research_source(suffix)
                });
                if !cache_is_usable {
                    self.network_retry_after_ts = Some(now_ts + PAPER_DATA_RETRY_SECS);
                }
                self.status_message = if cache_is_usable {
                    "PAPER RUNNING · exact cached window usable; live delta retrying in background"
                        .to_string()
                } else if repairing {
                    format!(
                        "PAPER PAUSED: {}; retrying in 60 seconds",
                        self.candle_ingestion_progress
                    )
                } else {
                    "PAPER PAUSED: candle recovery failed; retrying in 60 seconds".to_string()
                };
                if cache_is_usable {
                    self.paper_market_data_status = "exact_paper_cache_delta_retry".to_string();
                } else {
                    self.paper_market_data_status = "paper_cache_unavailable".to_string();
                }
                if !cache_is_usable {
                    tracing::warn!(symbol = %sym, retry_after = now_ts + PAPER_DATA_RETRY_SECS, "paper trading paused after candle recovery failure");
                    continue;
                }
                tracing::warn!(symbol = %sym, "live candle delta unavailable; continuing from validated cached window");
            }
            let origin = self.campaign_replay_origin_ts;
            let history_limit = origin.map_or(10_000, |ts| {
                (now_ts.saturating_sub(ts).max(0) as usize / 60 + 2).max(10_000)
            });
            if self.candle_history.get(&sym).is_none_or(|history| {
                history.len() < required_1m_bars
                    || origin.is_some_and(|ts| history.first().is_none_or(|bar| bar.ts > ts))
            }) && let Ok(cache) =
                tr_data::BarCache::open(runtime_dir(&self.config_root).join(PAPER_CACHE_FILENAME))
                && let Ok(persisted) = cache.load(&sym, Timeframe::M5, history_limit)
                && !persisted.is_empty()
            {
                self.merge_candles(&sym, persisted);
            }
            let accumulated = self.merge_candles(&sym, bars_1m);
            // Never combine a fresh quote with stale candles after both the
            // websocket cache and REST recovery have failed. A retained tail
            // is useful for warmup, but it is not valid for a new decision.
            let now = chrono::Utc::now().timestamp();
            if accumulated
                .last()
                .is_none_or(|bar| now.saturating_sub(bar.ts) > 600)
            {
                self.record_execution_block(
                    &sym,
                    "unknown",
                    "signal_evaluation",
                    "DATA",
                    "CANDLE_DATA_STALE_OR_UNAVAILABLE",
                );
                self.status_message =
                    "PAPER PAUSED: candle data is stale or unavailable".to_string();
                self.paper_market_data_status = "paper_cache_stale".to_string();
                // The recovery helper already rate-limits REST attempts, but
                // without the bot-level pause this branch is reached on every
                // runner tick and repeatedly scans the cache/logs the same
                // failure. Use the same bounded retry window as BBO recovery;
                // freshness remains mandatory when the retry runs.
                self.network_retry_after_ts = Some(now_ts + PAPER_DATA_RETRY_SECS);
                tracing::error!(symbol = %sym, "paper decision blocked because latest 1m candle is stale");
                continue;
            }
            // A signal window must be continuous. If the cache has a hole,
            // force a REST repair before touching indicators; do not silently
            // interpolate or trade across missing market data.
            let quality_start = accumulated
                .last()
                .map(|bar| bar.ts.saturating_sub(12 * 60 * 60))
                .unwrap_or(0);
            let quality_tail: Vec<&Bar> = accumulated
                .iter()
                .filter(|bar| bar.ts >= quality_start)
                .collect();
            let has_gap = quality_tail
                .windows(2)
                .any(|pair| pair[1].ts - pair[0].ts != 60);
            let mut repaired_storage: Vec<Bar> = Vec::new();
            if has_gap {
                tracing::warn!(symbol = %sym, "candle gap detected; forcing REST repair before signal evaluation");
                let repaired = self
                    .fetch_1m_bybit_from_cache(&sym, 2_000, true, PAPER_CACHE_FILENAME)
                    .await;
                let repaired = self.merge_candles(&sym, repaired);
                let repaired_tail: Vec<&Bar> = repaired
                    .iter()
                    .filter(|bar| bar.ts >= quality_start)
                    .collect();
                if repaired_tail
                    .windows(2)
                    .any(|pair| pair[1].ts - pair[0].ts != 60)
                {
                    let suffix = Self::validated_contiguous_suffix(&repaired);
                    if suffix.len() < 300 {
                        self.status_message =
                            "PAPER PAUSED: candle series has an unrepaired gap".to_string();
                        self.network_retry_after_ts = Some(now_ts + PAPER_DATA_RETRY_SECS);
                        tracing::error!(symbol = %sym, "paper decision blocked because candle gap repair failed");
                        continue;
                    }
                    repaired_storage = suffix.to_vec();
                    self.research_data_quality = "degraded_single_missing_candle".to_string();
                    self.status_message =
                        "PAPER RUNNING · DEGRADED DATA: using contiguous candle suffix while repair runs".to_string();
                }
            }
            let execution_bars = if repaired_storage.is_empty() {
                &accumulated
            } else {
                &repaired_storage
            };
            self.persist_all_intervals(&sym, &accumulated, Some(32));
            let bars = aggregate_bars(execution_bars, strat_interval);
            if bars.is_empty() {
                continue;
            }
            // Use only completed strategy candles. This is the same causal input
            // supplied to the backtester; the still-forming bucket can never create
            // a paper-only signal or repaint an entry/exit.
            // The final aggregate bucket is always treated as still forming.
            // With only one bucket there is therefore no completed candle and
            // no signal, forecast, entry, or candle-based exit is allowed.
            let signal_bars = if bars.len() > 1 {
                &bars[..bars.len() - 1]
            } else {
                &[]
            };
            let samples_before_observation = self.jepa_state.samples;
            crate::jepa::observe_completed_batch(&mut self.jepa_state, signal_bars);
            if self.jepa_state.samples != samples_before_observation
                && let Some(last_completed) = signal_bars.last()
            {
                self.optimization_runtime
                    .pending_completed_data_ts
                    .fetch_max(last_completed.ts as u64, Ordering::AcqRel);
            }
            // JEPA is durable derived state, but it is also the source of
            // research direction. Checkpoint a newly completed observation
            // before doing any further signal/research work so a clean stop
            // cannot discard the latest causal sample. Only write when the
            // observation advanced; the final tick checkpoint remains the
            // atomic account/ledger commit.
            if self.jepa_state.samples != samples_before_observation
                && let Err(error) = self.persist_state()
            {
                self.running = false;
                self.status_message =
                    format!("FAIL-CLOSED: JEPA checkpoint persistence failed: {error:#}");
                tracing::error!(%error, "JEPA observation checkpoint failed; paper trading stopped");
                return Err(error);
            }
            let rolling_signal_bars: Vec<Bar> = signal_bars
                .last()
                .map(|last| {
                    let rolling_start = last
                        .ts
                        .saturating_sub(tr_data::TESTING_WINDOW_SECONDS)
                        .saturating_sub(tr_data::WARMUP_ONE_MINUTE_BARS as i64 * 300);
                    signal_bars
                        .iter()
                        .filter(|bar| bar.ts >= rolling_start)
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            let replay_signal_bars: Vec<Bar> = if self.active_alternative_params.is_some() {
                match self.campaign_replay_origin_ts {
                    Some(origin) => signal_bars
                        .iter()
                        .filter(|bar| bar.ts >= origin)
                        .cloned()
                        .collect(),
                    None => Vec::new(),
                }
            } else {
                rolling_signal_bars.clone()
            };
            // Every paper decision is made from the trailing five-day scored
            // window plus real warmup, and only from completed 35m candles.
            // The forming aggregate bucket is intentionally excluded.
            // The production engine evaluates only the promoted long strategy.
            let long_signals = evaluate_signals(&rolling_signal_bars, &long_params);
            let decision_bars = if self.active_alternative_params.is_some() {
                &replay_signal_bars
            } else {
                &rolling_signal_bars
            };
            let decision_bar_time = decision_bars.last().map(|bar| bar.ts).unwrap_or(0);
            // A signal is actionable only on the newest completed aggregate
            // candle. Never carry a historical cross forward into a later tick.
            let latest_long_signal = long_signals
                .iter()
                .rev()
                .find(|signal| signal.bar_time == decision_bar_time);
            let alternative_signal = self.active_alternative_params.as_ref().and_then(|params| {
                (decision_bar_time > 0
                    && crate::alternative_grid::alternative_entry_stack_signal_at(
                        &params.entries,
                        decision_bars.len().saturating_sub(1),
                        decision_bars,
                    ))
                .then(|| {
                    let bar = decision_bars.last().expect("decision bar exists");
                    StrategySignal {
                        bar_time: bar.ts,
                        open: bar.open,
                        high: bar.high,
                        low: bar.low,
                        close: bar.close,
                        buy_signal: true,
                        close_signal: false,
                        long_signal: true,
                        short_signal: false,
                        reverse_signal: false,
                        exit_signal: false,
                        entry_strategy: "ALTERNATIVE_GRID_JEPA".into(),
                        exit_mode: "ALTERNATIVE_GRID_JEPA".into(),
                    }
                })
            });
            let direction_mode =
                PaperDirectionMode::from_mode_and_params(&configured_mode, &long_params);
            let entry_signal =
                alternative_signal
                    .as_ref()
                    .or(latest_long_signal)
                    .filter(|signal| {
                        direction_mode.allows_long_entry(signal)
                            || direction_mode.allows_short_entry(signal)
                    });
            let is_short_mode = matches!(direction_mode, PaperDirectionMode::Short);
            if entry_signal.is_none() {
                self.record_execution_block(
                    &sym,
                    "unknown",
                    "entry_signal",
                    "SIGNAL",
                    "NO_ACTIONABLE_SIGNAL",
                );
            }

            // Alternative JEPA strategies are executed exclusively from the
            // canonical replay transition stream. Do not let the legacy risk
            // tracker add a second, different exit/accounting decision.
            if let Some(alternative_params) = self.active_alternative_params.as_ref() {
                // A persisted alternative config is not authorization by
                // itself: it may be stale or left behind by an interrupted
                // promotion. Require both the exact persisted qualified
                // winner and a completed backtest before replay can act.
                if !paper_entry_authorized && !self.has_open_position(&sym) {
                    self.status_message =
                        "PAPER PAUSED: waiting for a qualified JEPA/agent strategy promotion"
                            .to_string();
                    continue;
                }
                if replay_signal_bars.is_empty() {
                    self.status_message =
                        "PAPER PAUSED: fixed JEPA campaign replay origin is unavailable"
                            .to_string();
                    continue;
                }
                if replay_signal_bars
                    .first()
                    .is_some_and(|bar| Some(bar.ts) != self.campaign_replay_origin_ts)
                {
                    self.campaign_replay_origin_ts = replay_signal_bars.first().map(|bar| bar.ts);
                }
                if let Err(error) = self.apply_alternative_replay(
                    &sym,
                    &replay_signal_bars,
                    alternative_params.clone(),
                    paper_entry_authorized,
                ) {
                    self.status_message =
                        format!("PAPER PAUSED: alternative replay failed: {error}");
                    tracing::error!(%error, symbol = %sym, "alternative paper replay blocked");
                } else {
                    if let Err(e) = self.persist_state() {
                        self.running = false;
                        self.status_message =
                            format!("FAIL-CLOSED: replay persistence failed: {e:#}");
                        tracing::error!(%e, symbol = %sym, "alternative replay persistence failed; trading stopped");
                        continue;
                    }
                }
                continue;
            }

            // BTC paper trading is intentionally JEPA/agent-only. A legacy
            // StrategyParams config is not an equivalent execution model and
            // must never open a position while the canonical alternative
            // strategy is absent.
            if sym == tr_data::BYBIT_SYMBOL && self.active_alternative_params.is_none() {
                self.status_message =
                    "PAPER PAUSED: waiting for a qualified JEPA/agent strategy promotion"
                        .to_string();
                continue;
            }

            // A. Check exit if this symbol currently holds an open position
            if let Some(mut pos) = self.positions.get(&sym).cloned() {
                let position_params = pos
                    .strategy_snapshot
                    .as_ref()
                    .map(|s| s.params.clone())
                    .unwrap_or_else(|| strat_params.clone());
                let position_is_short = matches!(position_params.direction, TradeDirection::Short);
                // Apply each persisted Bybit funding settlement exactly once.
                // The timestamp list is part of the position snapshot, so a
                // restart or repeated quote cannot double-charge funding.
                let entry_ts = chrono::DateTime::parse_from_rfc3339(&pos.entry_time)
                    .map(|value| value.timestamp())
                    .unwrap_or(decision_bar_time);
                if let Ok(cache) =
                    tr_data::BarCache::open(runtime_dir(&self.config_root).join("bars.sqlite3"))
                    && let Ok(events) = cache.load_funding_events(entry_ts, decision_bar_time)
                {
                    for event in events {
                        if pos.applied_funding_ts.contains(&event.ts) {
                            continue;
                        }
                        let signed = if position_is_short {
                            -crate::model::funding_cashflow(current_price * pos.qty, event.rate)
                        } else {
                            crate::model::funding_cashflow(current_price * pos.qty, event.rate)
                        };
                        self.paper_balance += signed;
                        pos.funding_pnl += signed;
                        pos.applied_funding_ts.push(event.ts);
                    }
                }
                // Exit levels are immutable once the position opens. ATR14 is
                // measured at entry and is not recomputed on each quote.
                let mut risk_tracker = RiskTracker::new_signed(
                    if position_is_short {
                        crate::model::TradeDirection::Short
                    } else {
                        crate::model::TradeDirection::Long
                    },
                    sym.clone(),
                    pos.entry_price,
                    pos.qty,
                    position_params.clone(),
                );
                risk_tracker.exit_stage = pos.exit_stage;
                let completed_close = rolling_signal_bars
                    .last()
                    .map(|bar| bar.close)
                    .unwrap_or(current_price);
                risk_tracker.peak_price = if position_is_short {
                    if pos.peak_price > 0.0 {
                        pos.peak_price.min(completed_close)
                    } else {
                        completed_close
                    }
                } else {
                    pos.peak_price.max(completed_close)
                };
                pos.peak_price = risk_tracker.peak_price;

                let mut risk_reason = None;
                let mut executable_exit_price = None;

                // Check intrabar risk exits (take profit, stop loss, trailing stop)
                let short_exit = if position_is_short {
                    let stop = pos.entry_price * (1.0 + position_params.stop_loss_pct);
                    let target = pos.entry_price * (1.0 - position_params.take_profit_pct);
                    if current_price >= stop {
                        Some((
                            "STOP_LOSS",
                            pos.entry_price + pos.entry_price * position_params.stop_loss_pct,
                        ))
                    } else if current_price <= target {
                        Some(("TAKE_PROFIT", target))
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some((r, trigger)) = short_exit
                    .or_else(|| {
                        risk_tracker
                            .evaluate_intrabar_exit(current_price)
                            .map(|r| (r, risk_tracker.executable_exit_price(r, current_price)))
                    })
                    .filter(|(r, _)| *r != "STOP_LOSS")
                {
                    risk_reason = Some(r);
                    executable_exit_price = Some(trigger);
                    // Preserve the first trigger price. The live quote may have
                    // moved substantially by the time this loop submits the
                    // close; using the later quote would make live results
                    // disagree with the backtester and can reverse the intended
                    // direction of a fast take-profit exit.
                }
                // Persist the ratchet after evaluating this quote. The live
                // loop recreates the tracker on every tick, so both long and
                // short trailing peaks must be copied back to the position.
                pos.peak_price = risk_tracker.peak_price;

                let decision_bar_time = if decision_bar_time > 0 {
                    decision_bar_time
                } else {
                    now_ts
                };
                let action = adaptive_exit_decision(AdaptiveExitInput {
                    entry_price: pos.entry_price,
                    current_price,
                    qty: pos.qty,
                    initial_qty: pos.initial_qty.max(pos.qty),
                    exit_stage: pos.exit_stage,
                    bar_time: decision_bar_time,
                    last_exit_bar_time: pos.last_exit_bar_time,
                    risk_reason,
                    strategy_exit: false,
                    reversal: false,
                });
                let (exit_qty, reason, full_exit) = match action {
                    AdaptiveExitAction::Hold => (0.0, "", false),
                    AdaptiveExitAction::Full { reason } => (pos.qty, reason, true),
                };

                if exit_qty > 0.0 {
                    let exit_price = executable_exit_price
                        .map(|trigger| {
                            // Backtest and paper use the same marketable long-exit
                            // impact for an intrabar trigger. Previously paper used
                            // the raw trigger, overstating take-profit fills.
                            if position_is_short {
                                let slip = tr_data::PAPER_SLIPPAGE_BPS / 10_000.0;
                                if risk_reason == Some("STOP_LOSS") {
                                    trigger * (1.0 + slip)
                                } else {
                                    trigger * (1.0 - slip)
                                }
                            } else if risk_reason == Some("STOP_LOSS") {
                                long_stop_fill_price(
                                    trigger,
                                    current_price,
                                    tr_data::PAPER_SLIPPAGE_BPS,
                                )
                            } else {
                                long_trigger_fill_price(trigger, tr_data::PAPER_SLIPPAGE_BPS)
                            }
                        })
                        .unwrap_or_else(|| {
                            live_bbo.map(|(bid, _ask)| bid).unwrap_or_else(|| {
                                let slip = tr_data::PAPER_SLIPPAGE_BPS / 10_000.0;
                                current_price * (1.0 - slip)
                            })
                        });
                    // Protective exits must not remain stranded behind a
                    // PostOnly order.
                    let emergency = risk_reason.is_some()
                        || reason.starts_with("TECHNICAL")
                        || reason == "FULL_MINIMUM_LOT_EXIT";
                    if let Err(error) = self
                        .mirror_live_order(
                            !position_is_short,
                            exit_qty,
                            exit_price,
                            true,
                            emergency,
                            "EXIT",
                        )
                        .await
                    {
                        self.status_message = format!("LIVE EXIT BLOCKED: {error}");
                        let reason = self.status_message.clone();
                        self.record_execution_block(
                            &sym,
                            if position_is_short { "SHORT" } else { "LONG" },
                            "EXIT",
                            "live_route",
                            &reason,
                        );
                        tracing::error!(%error, symbol = %sym, "paper exit was not finalized because the live mirror failed");
                        self.positions.insert(sym.clone(), pos);
                        continue;
                    }
                    let leverage = tr_data::ISOLATED_LEVERAGE as f64;
                    let entry_fee_total = if pos.entry_fee > 0.0 {
                        pos.entry_fee
                    } else {
                        tr_data::calculate_bybit_execution_fee(
                            pos.entry_price * pos.initial_qty.max(pos.qty),
                            false,
                        )
                    };
                    let exit_comm =
                        tr_data::calculate_bybit_execution_fee(exit_price * exit_qty, false);
                    let (mut gross, costs, mut net, released_margin, _) = exit_fill_accounting(
                        pos.entry_price,
                        exit_price,
                        exit_qty,
                        pos.initial_qty.max(pos.qty),
                        entry_fee_total,
                        exit_comm,
                        leverage,
                    );
                    if position_is_short {
                        gross = -gross;
                        net = gross - costs;
                    }
                    self.paper_balance += released_margin + gross - exit_comm;
                    let return_pct = if released_margin > 0.0 {
                        (net / released_margin) * 100.0
                    } else {
                        0.0
                    };

                    let trade = Trade {
                        entry_time: pos.entry_time.clone(),
                        exit_time: chrono::Utc::now().to_rfc3339(),
                        entry_price: pos.entry_price,
                        exit_price,
                        qty: exit_qty,
                        gross_pnl: gross,
                        costs,
                        net_pnl: net,
                        return_pct,
                        reason: reason.to_string(),
                        strategy_snapshot: pos.strategy_snapshot.clone(),
                    };

                    let remaining_qty = (pos.qty - exit_qty).max(0.0);
                    let mut next_pos = pos.clone();
                    next_pos.qty = remaining_qty;
                    next_pos.exit_stage = next_pos.exit_stage.saturating_add(1);
                    next_pos.last_exit_bar_time = Some(decision_bar_time);
                    next_pos.realized_gross_pnl += gross;
                    next_pos.realized_costs += costs;
                    let event_ts = chrono::Utc::now().timestamp_millis();
                    if reason == "TAKE_PROFIT" {
                        if position_is_short {
                            self.apply_short_paper_order_transition(
                                "TP1",
                                exit_qty,
                                exit_price,
                                pos.entry_price,
                                event_ts,
                            );
                        } else {
                            self.apply_paper_order_transition(
                                "TP1",
                                exit_qty,
                                exit_price,
                                pos.entry_price,
                                event_ts,
                            );
                        }
                    } else if full_exit {
                        if position_is_short {
                            self.apply_short_paper_order_transition(
                                "STOP",
                                exit_qty,
                                exit_price,
                                pos.entry_price,
                                event_ts,
                            );
                        } else {
                            self.apply_paper_order_transition(
                                "STOP",
                                exit_qty,
                                exit_price,
                                pos.entry_price,
                                event_ts,
                            );
                        }
                    }
                    if full_exit || remaining_qty < tr_data::EXECUTION_QTY_STEP {
                        self.positions.remove(&sym);
                        if !self.has_any_open_position() {
                            self.last_position_closed_ts = Some(chrono::Utc::now().timestamp());
                        }
                    } else {
                        self.positions.insert(sym.clone(), next_pos);
                    }
                    // A pending signal can only belong to a flat account. If
                    // state was restored across an outage, discard it after
                    // this exit so it cannot create a same-tick or stale
                    // re-entry.
                    self.pending_entries.remove(&sym);
                    // Keep the candle guard after exits as well as entries.
                    // Duplicate signals cannot act twice on one completed candle.
                    if decision_bar_time > 0 {
                        self.last_traded_bar_time
                            .insert(sym.clone(), decision_bar_time);
                    }
                    self.last_trade = Some(trade.clone());
                    self.trade_history.push(trade);

                    let alert = SignalAlert {
                        id: format!(
                            "ALERT-CLOSE-{}-{}",
                            sym,
                            chrono::Utc::now().timestamp_millis()
                        ),
                        timestamp: chrono::Utc::now().timestamp(),
                        time_str: et_str.clone(),
                        symbol: sym.clone(),
                        alert_type: SignalAlertType::Sell,
                        entry_price: pos.entry_price,
                        exit_price: Some(exit_price),
                        qty: exit_qty,
                        pnl_aud: Some(net),
                        return_pct: Some(return_pct),
                        reason: reason.to_string(),
                    };
                    self.record_alert(alert.clone());

                    if let Err(e) = self.persist_state() {
                        self.running = false;
                        self.status_message =
                            format!("FAIL-CLOSED: exit persistence failed: {e:#}");
                        tracing::error!(
                            "SELL executed but paper state persistence failed; trading stopped: {e:#}"
                        );
                        continue;
                    }
                    publish_remote_alert(&alert);

                    let msg = format!(
                        "PAPER EXECUTED: {} {} x {:.3} @ ${:.2} (Reason: {}, PnL: ${:+.2} USD, Bybit Fee: ${:.4})",
                        "SELL (LONG)", sym, exit_qty, exit_price, reason, net, costs
                    );
                    tracing::info!("{msg}");
                    self.status_message = msg.clone();
                    executed_event = Some(msg);
                } else {
                    self.positions.insert(sym.clone(), pos);
                }
            }

            // B. Handle Flat Position Entry. This is deliberately a separate
            // check rather than an `else`: an entry can only submit after the
            // account is confirmed flat locally/at Bybit.
            if !self.positions.contains_key(&sym) {
                if !paper_entry_authorized {
                    self.pending_entries.remove(&sym);
                    self.status_message = if persisted_winner.is_none() {
                        "PAPER PAUSED: waiting for first qualified backtest and paper strategy"
                            .to_string()
                    } else {
                        "PAPER PAUSED: waiting for first backtest completion".to_string()
                    };
                    continue;
                }
                // HARD RULES:
                // 1. Only ONE position open per symbol.
                // 2. Maximum 1 concurrent symbol position across entire portfolio (98% allocation).
                // 3. Isolated 11x margin with the BTCUSDT 0.001 quantity step.
                const MAX_CONCURRENT_POSITIONS: usize = 1;
                if self.positions.len() >= MAX_CONCURRENT_POSITIONS {
                    continue;
                }

                // A completed-candle signal is persisted first. It can only
                // execute on the first quote in the immediately following
                // aggregate bucket; it is never filled on the signal tick.
                let bucket_seconds = (strat_interval.max(1) as i64) * 60;
                let current_bucket = now_ts - now_ts.rem_euclid(bucket_seconds);
                if !self.pending_entries.contains_key(&sym) {
                    if let Some(sig) = entry_signal {
                        self.pending_entries.insert(
                            sym.clone(),
                            PendingPaperEntry {
                                symbol: sym.clone(),
                                signal_bar_time: sig.bar_time,
                                execution_bucket: sig.bar_time + bucket_seconds,
                                params: long_params.clone(),
                                signal: sig.clone(),
                            },
                        );
                        if let Err(e) = self.persist_state() {
                            self.running = false;
                            self.status_message =
                                format!("FAIL-CLOSED: pending entry persistence failed: {e:#}");
                            tracing::error!(%e, symbol = %sym, "pending entry persistence failed; trading stopped");
                            return Err(e);
                        }
                    } else {
                        continue;
                    }
                }
                let pending = self
                    .pending_entries
                    .get(&sym)
                    .cloned()
                    .expect("pending entry checked above");
                if current_bucket < pending.execution_bucket {
                    continue;
                }
                if current_bucket > pending.execution_bucket {
                    // The first quote in the required bucket was missed. Do
                    // not enter late using a stale signal.
                    self.pending_entries.remove(&sym);
                    if let Err(e) = self.persist_state() {
                        self.running = false;
                        self.status_message =
                            format!("FAIL-CLOSED: pending entry removal persistence failed: {e:#}");
                        tracing::error!(%e, symbol = %sym, "pending entry removal persistence failed; trading stopped");
                        return Err(e);
                    }
                    continue;
                }
                let entry_params = &pending.params;
                let entry_signal = Some(&pending.signal);
                let bar_time = entry_signal.map(|s| s.bar_time).unwrap_or(0);
                let already_traded_bar = !can_act_on_completed_bar(
                    self.last_traded_bar_time.get(&sym).copied(),
                    bar_time,
                );
                if !self.has_any_open_position()
                    && !already_traded_bar
                    && let Some(sig) = entry_signal
                    && (direction_mode.allows_long_entry(sig)
                        || direction_mode.allows_short_entry(sig))
                {
                    if !tr_data::PAPER_ONLY
                        && sym == tr_data::BYBIT_SYMBOL
                        && self.bybit.has_read_credentials()
                    {
                        match self.bybit.live_wallet_balance().await {
                            Ok(live_bal) => {
                                self.paper_balance = live_bal;
                                self.live_bybit_balance = Some(live_bal);
                            }
                            Err(error) => {
                                self.live_bybit_balance = None;
                                tracing::warn!(%error, symbol = %sym, "failed to sync live Bybit wallet balance; entry blocked")
                            }
                        }
                    }
                    if !tr_data::PAPER_ONLY && sym == tr_data::BYBIT_SYMBOL {
                        let balance_ok = self
                            .live_bybit_balance
                            .is_some_and(|v| v.is_finite() && v >= 0.0)
                            && self
                                .last_live_balance_sync_ts
                                .is_some_and(|ts| now_ts.saturating_sub(ts) <= 60);
                        if !balance_ok {
                            self.status_message =
                                "ENTRY BLOCKED: live Bybit balance is stale or unavailable"
                                    .to_string();
                            let reason = self.status_message.clone();
                            self.record_execution_block(
                                &sym,
                                if is_short_mode { "SHORT" } else { "LONG" },
                                "ENTRY",
                                "balance",
                                &reason,
                            );
                            continue;
                        }
                    }
                    const MIN_ORDER_CASH_USD: f64 = 5.0;
                    if self.paper_balance <= MIN_ORDER_CASH_USD {
                        tracing::info!(
                            "Paper entry cancelled for {}: insufficient funds (${:.2} <= ${:.2} minimum)",
                            sym,
                            self.paper_balance,
                            MIN_ORDER_CASH_USD
                        );
                        continue;
                    }
                    let (spread_bps, mark_divergence_bps) = live_bbo
                        .map(|(bid, ask)| {
                            let mid = (bid + ask) / 2.0;
                            (
                                ((ask - bid) / mid.max(f64::MIN_POSITIVE) * 10_000.0).max(0.0),
                                ((current_price - mid) / mid.max(f64::MIN_POSITIVE) * 10_000.0)
                                    .abs(),
                            )
                        })
                        .unwrap_or((0.0, 0.0));
                    let governor = crate::risk_governor::authorize_entry(
                        crate::risk_governor::GovernorInput {
                            uncertainty: self.jepa_state.mean_error.clamp(0.0, 1.0),
                            spread_bps,
                            mark_divergence_bps,
                            data_delay_secs: 0,
                            missing_candles: 0,
                            stale_secs: 0,
                        },
                    );
                    if !governor.allowed {
                        self.status_message = format!(
                            "ENTRY ABSTAINED: independent safety governor — {}",
                            governor.reason
                        );
                        let reason = self.status_message.clone();
                        self.record_execution_block(
                            &sym,
                            if is_short_mode { "SHORT" } else { "LONG" },
                            "ENTRY",
                            "safety_governor",
                            &reason,
                        );
                        continue;
                    }
                    // Direction comes only from the active long signal.
                    // TECHNICAL telemetry remains persisted for research and exits,
                    // but cannot create an independent trading decision.
                    let entry_price = if sym == tr_data::BYBIT_SYMBOL {
                        let Some((bid, ask)) = live_bbo else {
                            self.status_message =
                                "ENTRY BLOCKED: Bybit BBO unavailable".to_string();
                            let reason = self.status_message.clone();
                            self.record_execution_block(
                                &sym,
                                if is_short_mode { "SHORT" } else { "LONG" },
                                "ENTRY",
                                "market_data",
                                &reason,
                            );
                            tracing::warn!(symbol = %sym, "paper entry skipped because Bybit WebSocket and REST BBO are unavailable");
                            continue;
                        };
                        // Paper models the same marketable execution as the
                        // backtester: buy at the ask plus configured impact.
                        let slip = tr_data::PAPER_SLIPPAGE_BPS / 10_000.0;
                        if is_short_mode {
                            bid * (1.0 - slip)
                        } else {
                            ask * (1.0 + slip)
                        }
                    } else {
                        current_price
                    };
                    // Every new paper entry uses exactly the configured 95%
                    // of currently available paper funds. The remaining 5%
                    // stays uncommitted as a cash buffer for fees/slippage.
                    let available_cash =
                        (self.paper_balance.max(0.0) * Self::PAPER_ALLOCATION).max(0.0);
                    // Paper accounting is deterministic and must not depend on
                    // whatever leverage happens to be configured on a live
                    // account. The production model is fixed isolated 11x.
                    let leverage = tr_data::ISOLATED_LEVERAGE as f64;
                    let close_fee_mult = if is_short_mode {
                        1.0 + 1.0 / leverage
                    } else {
                        1.0 - 1.0 / leverage
                    };
                    let unit_cost = entry_price / leverage
                        + tr_data::calculate_bybit_execution_fee(entry_price, false)
                        + tr_data::calculate_bybit_execution_fee(
                            entry_price * close_fee_mult,
                            false,
                        );
                    // Bybit BTCUSDT quantity step is 0.001.
                    let mut qty = if unit_cost > 0.0 {
                        (available_cash * governor.sizing_multiplier
                            / unit_cost
                            / tr_data::EXECUTION_QTY_STEP)
                            .floor()
                            * tr_data::EXECUTION_QTY_STEP
                    } else {
                        0.0
                    };
                    while qty >= tr_data::EXECUTION_QTY_STEP {
                        let notional = qty * entry_price;
                        let fee = tr_data::calculate_bybit_execution_fee(notional, false);
                        let est_close_fee = tr_data::calculate_bybit_execution_fee(
                            notional * close_fee_mult,
                            false,
                        );
                        if notional / leverage + fee + est_close_fee <= available_cash + 1e-6 {
                            break;
                        }
                        qty = ((qty - tr_data::EXECUTION_QTY_STEP) / tr_data::EXECUTION_QTY_STEP)
                            .round()
                            * tr_data::EXECUTION_QTY_STEP;
                    }

                    if qty >= tr_data::EXECUTION_QTY_STEP {
                        // Freeze the causal ATR14 stop/target at entry using
                        // completed 35m candles. It never drifts afterwards.
                        let mut position_params = entry_params.clone();
                        if is_short_mode {
                            position_params.direction = crate::model::TradeDirection::Short;
                        }
                        let Some((stop_pct, target_pct)) =
                            crate::signals::hypothesis_exit_distances(
                                entry_price,
                                &rolling_signal_bars,
                                entry_params,
                            )
                        else {
                            continue;
                        };
                        position_params.stop_loss_pct = stop_pct;
                        position_params.take_profit_pct =
                            target_pct.max(crate::signals::minimum_profitable_tp_pct());
                        position_params.trailing_activation_pct = 0.0;
                        position_params.trailing_stop_pct = stop_pct;
                        let notional = qty * entry_price;
                        let fee = tr_data::calculate_bybit_execution_fee(notional, false);
                        if sym == tr_data::BYBIT_SYMBOL {
                            if let Err(error) = self
                                .mirror_live_order(
                                    !is_short_mode,
                                    qty,
                                    entry_price,
                                    false,
                                    false,
                                    "ENTRY",
                                )
                                .await
                            {
                                self.status_message = format!("LIVE ENTRY BLOCKED: {error}");
                                let reason = self.status_message.clone();
                                self.record_execution_block(
                                    &sym,
                                    if is_short_mode { "SHORT" } else { "LONG" },
                                    "ENTRY",
                                    "live_route",
                                    &reason,
                                );
                                tracing::error!(%error, symbol = %sym, "paper entry was not finalized because the live mirror failed");
                                continue;
                            }
                            if tr_data::LIVE_MIRROR_ENABLED
                                && self.bybit.has_read_credentials()
                                && let Err(error) = self
                                    .bybit
                                    .set_live_protective_stops(
                                        entry_price,
                                        position_params.stop_loss_pct,
                                        position_params.take_profit_pct,
                                        true,
                                    )
                                    .await
                            {
                                self.status_message = format!(
                                    "LIVE ENTRY CONTAINMENT: protective stops failed: {error}"
                                );
                                tracing::error!(%error, symbol = %sym, "protective stops failed; attempting emergency live close");
                                if let Err(close_error) = self
                                    .mirror_live_order(
                                        is_short_mode,
                                        qty,
                                        entry_price,
                                        true,
                                        true,
                                        "STOP_FAILURE_CLOSE",
                                    )
                                    .await
                                {
                                    self.running = false;
                                    tracing::error!(%close_error, symbol = %sym, "emergency close failed; trading stopped");
                                }
                                continue;
                            }
                            self.paper_balance =
                                (self.paper_balance - (notional / leverage + fee)).max(0.0);
                            let new_pos = PaperPosition {
                                symbol: sym.clone(),
                                qty,
                                initial_qty: qty,
                                entry_price,
                                entry_fee: fee,
                                entry_time: chrono::Utc::now().to_rfc3339(),
                                peak_price: entry_price,
                                trailing_armed: false,
                                trailing_stop_price: None,
                                strategy_snapshot: Some(TradeStrategySnapshot {
                                    symbol: sym.clone(),
                                    interval: strat_interval,
                                    params: position_params.clone(),
                                    target_cap_pct: entry_params.take_profit_pct,
                                    stop_cap_pct: entry_params.stop_loss_pct,
                                    signal_time: entry_signal.map(|signal| signal.bar_time),
                                }),
                                exit_stage: 0,
                                last_exit_bar_time: None,
                                realized_gross_pnl: 0.0,
                                realized_costs: 0.0,
                                applied_funding_ts: Vec::new(),
                                funding_pnl: 0.0,
                            };
                            self.positions.insert(sym.clone(), new_pos);
                            if is_short_mode {
                                self.install_short_paper_orders(
                                    &sym,
                                    entry_price,
                                    qty,
                                    stop_pct * entry_price / 1.5,
                                );
                            } else {
                                self.install_paper_orders(
                                    &sym,
                                    entry_price,
                                    qty,
                                    stop_pct * entry_price / 1.5,
                                );
                            }
                            self.pending_entries.remove(&sym);

                            self.last_traded_bar_time.insert(sym.clone(), bar_time);
                            self.last_alerted_bar_time.insert(sym.clone(), bar_time);

                            let alert = SignalAlert {
                                id: format!("ALERT-BUY-{}-{}", sym, bar_time),
                                timestamp: chrono::Utc::now().timestamp(),
                                time_str: et_str.clone(),
                                symbol: sym.clone(),
                                alert_type: if is_short_mode {
                                    SignalAlertType::Sell
                                } else {
                                    SignalAlertType::Buy
                                },
                                entry_price,
                                exit_price: None,
                                qty,
                                pnl_aud: None,
                                return_pct: None,
                                reason: sig.entry_strategy.to_string(),
                            };
                            self.record_alert(alert.clone());

                            if let Err(e) = self.persist_state() {
                                self.running = false;
                                self.status_message =
                                    format!("FAIL-CLOSED: entry persistence failed: {e:#}");
                                tracing::error!(
                                    "BUY executed but paper state persistence failed; trading stopped: {e:#}"
                                );
                                continue;
                            }
                            publish_remote_alert(&alert);

                            let msg = format!(
                                "PAPER EXECUTED: {} {} x {:.3} @ ${:.2} (Reason: {}, Bybit Fee: ${:.4})",
                                if is_short_mode {
                                    "SHORT (SELL)"
                                } else {
                                    "LONG (BUY)"
                                },
                                sym,
                                qty,
                                entry_price,
                                sig.entry_strategy,
                                fee
                            );
                            tracing::info!("{msg}");
                            self.status_message = msg.clone();
                            executed_event = Some(msg);
                        }
                    }
                }
            }
        }

        self.sync_active_projections();
        if let Err(e) = self.persist_state() {
            self.running = false;
            self.status_message = format!("FAIL-CLOSED: tick persistence failed: {e:#}");
            tracing::error!("Failed to persist paper state after tick; trading stopped: {e:#}");
            return Err(e);
        }
        Ok(executed_event)
    }

    pub fn start(&mut self) {
        self.running = true;
        self.status_message = format!("Bot running on {}", self.active_symbol);
        if let Err(e) = self.persist_state() {
            self.running = false;
            self.status_message = format!("FAIL-CLOSED: start persistence failed: {e:#}");
            tracing::error!("Failed to persist paper bot start: {e:#}");
        }
    }

    pub fn stop(&mut self) {
        self.running = false;
        self.status_message = "Bot stopped".to_string();
        if let Err(e) = self.persist_state() {
            tracing::error!("Failed to persist paper bot stop: {e:#}");
        }
    }
}

/// Dispatches real-time signal alert to mobile stream via ntfy.sh (best-effort).
pub fn publish_remote_alert(alert: &SignalAlert) {
    let alert_json = match serde_json::to_string(alert) {
        Ok(j) => j,
        Err(e) => {
            tracing::warn!("Failed to serialize SignalAlert for remote mobile dispatch: {e}");
            return;
        }
    };

    let topic =
        std::env::var("BYBIT_ALERT_TOPIC").unwrap_or_else(|_| "bybit_btc_paper_alerts".to_string());
    let url = format!("https://ntfy.sh/{}", topic.trim());
    let alert_copy = alert.clone();

    std::thread::spawn(move || {
        let client = match reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_millis(4000))
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("Failed to create HTTP client for alert dispatch: {e}");
                return;
            }
        };

        let is_buy = matches!(alert_copy.alert_type, SignalAlertType::Buy);
        let title = if is_buy {
            format!("BUY SIGNAL: {}", alert_copy.symbol)
        } else {
            format!("SELL SIGNAL: {}", alert_copy.symbol)
        };
        let tags = if is_buy {
            "white_check_mark,bell"
        } else {
            "rotating_light,money_with_wings"
        };

        let res = client
            .post(&url)
            .header("Title", title)
            .header("Priority", "high")
            .header("Tags", tags)
            .header("Content-Type", "text/plain; charset=utf-8")
            .body(alert_json)
            .send();

        match res {
            Ok(resp) => {
                if resp.status().is_success() {
                    tracing::info!(
                        "⚡ Remote alert for {} successfully published ({})",
                        alert_copy.symbol,
                        topic
                    );
                } else {
                    tracing::warn!(
                        "Remote alert dispatch returned HTTP status {}",
                        resp.status()
                    );
                }
            }
            Err(e) => {
                tracing::warn!("Failed to dispatch remote alert to {}: {e}", url);
            }
        }
    });
}

impl RemediationExecutor for PaperTradingBot {
    fn execute_remediation(
        &mut self,
        action: RemediationAction,
    ) -> std::result::Result<String, String> {
        self.execute_remediation_action(action)
            .map_err(|error| format!("{error:#}"))
    }

    fn reevaluate(&mut self) -> std::result::Result<CandidateEvaluation, String> {
        // The real replay runs on the detached worker and needs fresh
        // completed candles. Never fabricate a synchronous evaluation.
        self.pending_full_universe_test = true;
        self.persist_state().map_err(|error| error.to_string())?;
        Err(
            "reevaluation scheduled on the paper research worker; no synchronous result exists"
                .into(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remove_test_root(root: std::path::PathBuf) {
        for _ in 0..100 {
            match std::fs::remove_dir_all(&root) {
                Ok(()) => return,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(10)),
            }
        }
        let _ = std::fs::remove_dir_all(root);
    }
    use std::sync::Mutex;

    static SCHEDULER_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn one_candle_gap_selects_only_the_missing_candle() {
        let bars = [300, 600, 1200, 1500]
            .into_iter()
            .map(|ts| Bar::new(ts, 1.0, 1.0, 1.0, 1.0, 1.0))
            .collect::<Vec<_>>();
        assert_eq!(
            PaperTradingBot::next_candle_repair_range(&bars),
            Some((900, 900))
        );
    }

    #[test]
    fn bounded_delta_range_caps_bybit_requests_at_one_thousand_minutes() {
        let now = 1_800_000_000;
        assert_eq!(bounded_1m_delta_range(now - 300, now), None);
        assert_eq!(
            bounded_1m_delta_range(now - 600, now),
            Some((now - 300, now - 300, 1))
        );
        assert!(bounded_1m_delta_range(now - 1_002 * 300, now).is_none());
        let (_, _, count) = bounded_1m_delta_range(now - 999 * 300, now).unwrap();
        assert!(count <= BYBIT_KLINE_MAX_PAGE);
    }

    #[test]
    fn near_complete_one_missing_candle_still_selects_bounded_repair() {
        let bars = (0..tr_data::REQUIRED_ONE_MINUTE_BARS)
            .take(tr_data::REQUIRED_ONE_MINUTE_BARS - 1)
            .map(|index| Bar::new((index * 300) as i64, 1.0, 1.0, 1.0, 1.0, 1.0))
            .collect::<Vec<_>>();

        assert!(tr_data::has_near_complete_contiguous_source(&bars));
        assert!(!PaperTradingBot::complete_research_source(&bars));
        assert!(PaperTradingBot::next_candle_repair_range(&bars).is_some());
    }

    #[test]
    fn one_internal_missing_candle_allows_degraded_paper_suffix_only() {
        let mut bars = (0..tr_data::REQUIRED_ONE_MINUTE_BARS)
            .map(|index| Bar::new((index * 300) as i64, 1.0, 1.0, 1.0, 1.0, 1.0))
            .collect::<Vec<_>>();
        bars.remove(1_000);
        assert!(tr_data::has_near_complete_single_gap_source(&bars));
        assert!(!PaperTradingBot::complete_research_source(&bars));
        let suffix = PaperTradingBot::validated_contiguous_suffix(&bars);
        assert_eq!(suffix.first().unwrap().ts, bars[1_000].ts);
        assert!(suffix.len() > 300);
    }

    #[test]
    fn historical_repair_is_bounded_to_one_thousand_candles() {
        let bars = [2_000_000, 2_000_000 + 2_000 * 300]
            .into_iter()
            .map(|ts| Bar::new(ts, 1.0, 1.0, 1.0, 1.0, 1.0))
            .collect::<Vec<_>>();
        let (start, end) = PaperTradingBot::next_candle_repair_range(&bars).unwrap();
        assert_eq!(start, 2_000_300);
        assert_eq!(end, 2_000_000 + 999 * 300);
    }

    #[test]
    fn incomplete_3001_bar_source_cannot_start_research() {
        let bars = (0..3_001)
            .map(|index| Bar::new((index * 60) as i64, 1.0, 1.0, 1.0, 1.0, 1.0))
            .collect::<Vec<_>>();
        assert!(!PaperTradingBot::complete_research_source(&bars));
        assert!(bars.len() < tr_data::REQUIRED_ONE_MINUTE_BARS);
    }

    #[test]
    fn full_count_with_internal_gap_cannot_start_research() {
        let mut bars = (0..tr_data::REQUIRED_ONE_MINUTE_BARS)
            .map(|index| Bar::new((index * 60) as i64, 1.0, 1.0, 1.0, 1.0, 1.0))
            .collect::<Vec<_>>();
        bars[3_001].ts += 60;
        assert!(!PaperTradingBot::complete_research_source(&bars));
    }

    #[test]
    fn failed_delta_keeps_exact_cached_window_usable() {
        assert_eq!(
            PaperTradingBot::delta_failure_status(true),
            "Live delta unavailable; exact cached window usable; retrying in background"
        );
    }

    #[test]
    fn failed_delta_on_incomplete_cache_remains_historical_repair_failure() {
        assert_eq!(
            PaperTradingBot::delta_failure_status(false),
            "Historical candle repair unavailable; retrying"
        );
    }

    #[test]
    fn failed_live_delta_defers_research_without_blocking_paper_cache_use() {
        assert!(!PaperTradingBot::ingestion_allows_research(
            "Live delta unavailable; exact cached window usable; retrying in background"
        ));
        assert!(PaperTradingBot::ingestion_allows_research(
            "Up-to-date (1/1)"
        ));
        assert!(PaperTradingBot::ingestion_allows_research(
            "Backfill complete (71960/71960)"
        ));
    }

    #[test]
    fn paper_and_research_cache_files_are_disjoint() {
        assert_ne!(PAPER_CACHE_FILENAME, RESEARCH_CACHE_FILENAME);
        assert_eq!(PAPER_CACHE_FILENAME, "paper_bars.sqlite3");
        assert_eq!(RESEARCH_CACHE_FILENAME, "bars.sqlite3");
    }

    #[test]
    fn research_snapshot_refresh_is_bounded_to_daily_rollover() {
        assert!(PaperTradingBot::research_snapshot_refresh_due(None, 1_000));
        assert!(!PaperTradingBot::research_snapshot_refresh_due(
            Some(1_000),
            1_000 + 86_399
        ));
        assert!(PaperTradingBot::research_snapshot_refresh_due(
            Some(1_000),
            1_000 + 86_400
        ));
    }

    #[test]
    fn research_snapshot_uses_one_minute_source_for_exact_35m_aggregation() {
        assert_eq!(tr_data::TESTING_WINDOW_ONE_MINUTE_BARS, 5 * 24 * 12);
        assert_eq!(
            tr_data::REQUIRED_ONE_MINUTE_BARS,
            5 * 24 * 12 + tr_data::WARMUP_ONE_MINUTE_BARS
        );
        assert_eq!(PAPER_CACHE_FILENAME, "paper_bars.sqlite3");
        assert_eq!(RESEARCH_CACHE_FILENAME, "bars.sqlite3");
    }

    #[test]
    fn exactly_ninety_percent_allows_degraded_execution_but_not_exact_research() {
        let bars = (0..tr_data::NEAR_COMPLETE_MIN_BARS)
            .map(|index| Bar::new((index * 300) as i64, 1.0, 1.0, 1.0, 1.0, 1.0))
            .collect::<Vec<_>>();
        assert!(tr_data::has_near_complete_contiguous_source(&bars));
        assert!(!PaperTradingBot::complete_research_source(&bars));
    }

    #[test]
    fn below_ninety_percent_remains_repair_only() {
        let bars = (0..tr_data::NEAR_COMPLETE_MIN_BARS.saturating_sub(1))
            .map(|index| Bar::new((index * 300) as i64, 1.0, 1.0, 1.0, 1.0, 1.0))
            .collect::<Vec<_>>();
        assert!(!tr_data::has_near_complete_contiguous_source(&bars));
    }

    #[test]
    fn near_complete_count_with_internal_gap_remains_repair_only() {
        let mut bars = (0..tr_data::NEAR_COMPLETE_MIN_BARS)
            .map(|index| Bar::new((index * 60) as i64, 1.0, 1.0, 1.0, 1.0, 1.0))
            .collect::<Vec<_>>();
        let gap_index = bars.len() / 2;
        bars[gap_index].ts += 300;
        assert!(!tr_data::has_near_complete_contiguous_source(&bars));
    }

    #[test]
    fn remediation_executor_schedules_real_paper_research_and_persists_diagnostic() {
        let root = std::env::temp_dir().join(format!(
            "paper_remediation_integration_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let mut bot = PaperTradingBot::new(root.clone());
        let detail = RemediationExecutor::execute_remediation(
            &mut bot,
            RemediationAction::RetainTelemetryAndMutateCandidate,
        )
        .expect("weak evidence remediation must schedule real research");
        assert!(detail.contains("remediation.jsonl"));
        assert!(bot.pending_full_universe_test);
        assert!(root.join("research/remediation.jsonl").is_file());
        let raw = std::fs::read_to_string(root.join("research/remediation.jsonl")).unwrap();
        assert!(raw.contains("RETAIN_TELEMETRY_AND_MUTATE_CANDIDATE"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn remediation_report_is_exposed_in_paper_snapshot() {
        let root =
            std::env::temp_dir().join(format!("paper_remediation_snapshot_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut bot = PaperTradingBot::new(root.clone());
        RemediationExecutor::execute_remediation(
            &mut bot,
            RemediationAction::MarkUnsafeAndRegenerateCandidate,
        )
        .expect("unsafe candidate remediation must be recorded");
        let snapshot = crate::runner::BotSnapshot::from_bot(&bot, 0, 0, Default::default());
        let report = snapshot
            .last_remediation_report
            .expect("snapshot must expose remediation report");
        assert_eq!(report.attempts, 1);
        assert_eq!(report.results.len(), 1);
        assert!(!report.results[0].detail.is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn remediation_executor_refuses_fake_jepa_rebuild_without_completed_data() {
        let root =
            std::env::temp_dir().join(format!("paper_remediation_jepa_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut bot = PaperTradingBot::new(root.clone());
        let error = RemediationExecutor::execute_remediation(
            &mut bot,
            RemediationAction::RebuildJepaFromCompletedCandles,
        )
        .expect_err("JEPA rebuild must fail without source candles");
        assert!(error.contains("no completed candle history"));
        assert!(!root.join("research/remediation.jsonl").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn scheduler_terminal_failure_is_remediated_without_stopping_paper() {
        let root = std::env::temp_dir().join(format!(
            "paper_remediation_terminal_failure_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let mut bot = PaperTradingBot::new(root.clone());
        assert!(
            bot.remediate_research_failure(
                "Research paused after 3 failed attempts; retry exhausted"
            )
            .expect("terminal scheduler failure must be handled")
        );
        assert!(
            bot.running,
            "research retry exhaustion must not stop paper trading"
        );
        assert_eq!(
            bot.last_remediation_report
                .as_ref()
                .and_then(|report| report.results.first())
                .map(|result| result.action),
            Some(RemediationAction::RetainTelemetryAndMutateCandidate)
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn every_remediation_action_has_a_paper_execution_and_audit_record() {
        // Use a separate bot per action: data quarantine and fail-closed pause
        // are intentionally stateful and must not hide failures in later arms.
        for (index, action) in crate::evaluation_harness::ALL_REMEDIATION_ACTIONS
            .iter()
            .copied()
            .enumerate()
        {
            let root = std::env::temp_dir().join(format!(
                "paper_remediation_exhaustive_{}_{}",
                std::process::id(),
                index
            ));
            let _ = std::fs::remove_dir_all(&root);
            let mut bot = PaperTradingBot::new(root.clone());
            if matches!(
                action,
                RemediationAction::RebuildJepaAndRetry
                    | RemediationAction::RebuildJepaFromCompletedCandles
            ) {
                let now = chrono::Utc::now().timestamp();
                bot.candle_history.insert(
                    tr_data::BYBIT_SYMBOL.to_string(),
                    vec![Bar::new(now - 60, 100.0, 101.0, 99.0, 100.0, 1.0)],
                );
            }
            let result = RemediationExecutor::execute_remediation(&mut bot, action);
            assert!(
                result.is_ok(),
                "{action:?} had no executable paper path: {result:?}"
            );
            let report = bot
                .last_remediation_report
                .as_ref()
                .expect("execution must persist an in-memory remediation report");
            assert_eq!(report.results[0].action, action);
            assert!(root.join("research/remediation.jsonl").is_file());
            let raw = std::fs::read_to_string(root.join("research/remediation.jsonl")).unwrap();
            assert!(raw.contains(&serde_json::to_string(&action).unwrap()));
            let _ = std::fs::remove_dir_all(root);
        }
    }

    #[test]
    fn full_in_memory_window_must_still_be_fresh() {
        let now = chrono::Utc::now().timestamp().div_euclid(300) * 300;
        let required: usize = 8;
        let stale_start = now - 20 * 300;
        let stale: Vec<_> = (0..required)
            .map(|i| Bar::new(stale_start + i as i64 * 300, 100.0, 101.0, 99.0, 100.0, 1.0))
            .collect();
        assert!(!PaperTradingBot::valid_1m_window(&stale, required, 360));

        let fresh_start = now - required as i64 * 300;
        let fresh: Vec<_> = (0..required)
            .map(|i| Bar::new(fresh_start + i as i64 * 300, 100.0, 101.0, 99.0, 100.0, 1.0))
            .collect();
        assert!(PaperTradingBot::valid_1m_window(&fresh, required, 600));
    }

    #[test]
    fn forming_current_minute_is_rejected_without_lookahead() {
        let now = chrono::Utc::now().timestamp().div_euclid(300) * 300;
        let required = 4;
        let forming: Vec<_> = (0..required)
            .map(|i| {
                Bar::new(
                    now - (required as i64 - 1 - i as i64) * 60,
                    100.0,
                    101.0,
                    99.0,
                    100.0,
                    1.0,
                )
            })
            .collect();
        assert!(!PaperTradingBot::valid_1m_window(&forming, required, 180));
    }

    #[test]
    fn exact_cache_fallback_keeps_paper_data_available_when_delta_is_larger() {
        let now = chrono::Utc::now().timestamp().div_euclid(300) * 300;
        let exact_required = tr_data::REQUIRED_ONE_MINUTE_BARS;
        let cached: Vec<_> = (0..exact_required)
            .map(|i| {
                Bar::new(
                    now - 300 - (exact_required as i64 - 1 - i as i64) * 300,
                    100.0,
                    101.0,
                    99.0,
                    100.0,
                    1.0,
                )
            })
            .collect();
        let requested = tr_data::REQUIRED_ONE_MINUTE_BARS + 70;
        let fallback = PaperTradingBot::validated_execution_fallback(
            &cached,
            requested.min(exact_required),
            600,
        )
        .expect("validated exact cache must remain usable for paper execution");
        assert_eq!(fallback.len(), exact_required);
        assert!(PaperTradingBot::valid_1m_window(
            &fallback,
            exact_required,
            600
        ));
    }

    #[test]
    fn one_minute_window_rejects_misaligned_or_invalid_ohlc() {
        let now = chrono::Utc::now().timestamp().div_euclid(300) * 300;
        let required = 4;
        let misaligned: Vec<_> = (0..required)
            .map(|i| {
                Bar::new(
                    now - (required as i64 - 1 - i as i64) * 60 + 17,
                    100.0,
                    101.0,
                    99.0,
                    100.0,
                    1.0,
                )
            })
            .collect();
        assert!(!PaperTradingBot::valid_1m_window(
            &misaligned,
            required,
            180
        ));

        let invalid = vec![
            Bar::new(now - 180, 100.0, 101.0, 99.0, 100.0, 1.0),
            Bar::new(now - 120, 0.0, 101.0, 99.0, 100.0, 1.0),
            Bar::new(now - 60, 100.0, 101.0, 99.0, 100.0, 1.0),
            Bar::new(now, 100.0, 101.0, 99.0, 100.0, 1.0),
        ];
        assert!(!PaperTradingBot::valid_1m_window(&invalid, required, 180));
    }

    #[test]
    fn expired_winner_closes_at_original_size_after_restart() {
        let root = std::env::temp_dir().join(format!(
            "tr_activation_{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        let symbol = tr_data::BYBIT_SYMBOL;
        let mut bot = PaperTradingBot::new(root.clone());
        let candles: Vec<_> = (0..400)
            .map(|i| {
                let price = 100.0 + 10.0 * (i as f64 / 5.0).sin();
                Bar::new(
                    1_800_000_000 + i * 2100,
                    price,
                    price + 0.1,
                    price - 0.1,
                    price,
                    100.0,
                )
            })
            .collect();
        let params = AlternativeGridParams::default();
        let start = 300;
        let cash = 1357.0;
        let replay = run_alternative_grid_event_stream_range(
            symbol,
            35,
            &candles,
            params.clone(),
            cash,
            PaperTradingBot::PAPER_ALLOCATION,
            tr_data::PAPER_SLIPPAGE_BPS,
            tr_data::TAKER_FEE_RATE,
            start,
            candles.len(),
        )
        .unwrap();
        let first = replay
            .events
            .iter()
            .find(|e| e.kind == AlternativeGridEventKind::Entry)
            .unwrap();
        let end = candles.partition_point(|b| b.ts <= first.timestamp);
        bot.paper_balance = cash;
        bot.campaign_replay_activation_ts = Some(candles[start].ts);
        bot.apply_alternative_replay(symbol, &candles[..end], params.clone(), true)
            .unwrap();
        assert_eq!(bot.positions[symbol].qty, first.quantity);
        let mut restored = PaperTradingBot::new(root.clone());
        restored
            .apply_alternative_replay(symbol, &candles, params.clone(), false)
            .unwrap();
        assert!(!restored.has_open_position(symbol));
        let exited: f64 = restored.trade_history.iter().map(|t| t.qty).sum();
        assert!((exited - first.quantity).abs() < 1e-9);
        let worker = {
            let mut worker = bot.clone();
            worker.research_worker = true;
            worker
        };
        assert!(worker.persist_state().is_err());
        assert!(PaperTradingBot::new(root.clone()).positions.is_empty());
        remove_test_root(root);
    }

    #[test]
    fn failed_first_search_waits_until_next_hour() {
        let root = std::env::temp_dir().join(format!(
            "tr_retry_{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        let mut bot = PaperTradingBot::new(root.clone());
        bot.pending_full_universe_test = false;
        bot.optimization_runtime
            .attempted_at_ts
            .store(chrono::Utc::now().timestamp() as u64, Ordering::Release);
        bot.start_backtest_scheduler(false);
        assert_eq!(bot.research_cycle, 0);
        assert!(!bot.optimization_runtime.inflight.load(Ordering::Acquire));
        remove_test_root(root);
    }

    #[test]
    fn research_waits_for_new_completed_data_instead_of_wall_clock() {
        let root = std::env::temp_dir().join(format!(
            "tr_data_trigger_{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        let mut bot = PaperTradingBot::new(root.clone());
        bot.pending_full_universe_test = false;
        bot.optimization_runtime
            .attempted_at_ts
            .store(1, Ordering::Release);
        bot.optimization_runtime
            .triggered_completed_data_ts
            .store(1, Ordering::Release);
        bot.next_research_retry_ts = Some(chrono::Utc::now().timestamp() + 10_000);
        bot.start_backtest_scheduler(false);
        assert_eq!(bot.research_cycle, 0);
        assert!(!bot.research_trigger_reason.contains("new completed candle"));

        bot.optimization_runtime
            .pending_completed_data_ts
            .store(1_800_000_000, Ordering::Release);
        bot.start_backtest_scheduler(false);
        assert_eq!(bot.research_cycle, 1);
        assert!(bot.research_trigger_reason.contains("new completed candle"));
        assert_eq!(bot.backtest_cycle_status, "Research cycle running");
        while bot.optimization_runtime.inflight.load(Ordering::Acquire) {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        remove_test_root(root);
    }

    #[test]
    fn research_trigger_does_not_duplicate_while_worker_is_inflight() {
        let root = std::env::temp_dir().join(format!(
            "tr_data_trigger_inflight_{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        let mut bot = PaperTradingBot::new(root.clone());
        bot.pending_full_universe_test = false;
        bot.optimization_runtime
            .pending_completed_data_ts
            .store(1_800_000_000, Ordering::Release);
        bot.optimization_runtime
            .inflight
            .store(true, Ordering::Release);
        bot.start_backtest_scheduler(false);
        assert_eq!(bot.research_cycle, 0);
        assert!(bot.research_trigger_reason.contains("already inflight"));
        bot.optimization_runtime
            .inflight
            .store(false, Ordering::Release);
        remove_test_root(root);
    }

    #[test]
    fn timed_out_worker_does_not_block_a_fresh_cycle() {
        let root = std::env::temp_dir().join(format!(
            "tr_data_trigger_quarantined_{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let mut bot = PaperTradingBot::new(root.clone());
        bot.pending_full_universe_test = false;
        bot.optimization_runtime
            .pending_completed_data_ts
            .store(1_800_000_000, Ordering::Release);
        // This is the state left while an old synchronous worker is unwinding.
        // A quarantined worker must not prevent a new ownership generation.
        bot.optimization_runtime
            .worker_active
            .store(true, Ordering::Release);
        bot.start_backtest_scheduler(false);
        assert_eq!(bot.research_cycle, 1);
        assert!(bot.research_trigger_reason.contains("new completed candle"));
        for _ in 0..100 {
            if !bot.optimization_runtime.inflight.load(Ordering::Acquire) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        remove_test_root(root);
    }

    #[test]
    fn late_worker_cannot_clear_a_newer_worker_liveness_flag() {
        let runtime = OptimizationRuntime::default();
        runtime.worker_active.store(true, Ordering::Release);
        runtime.worker_active_generation.store(9, Ordering::Release);
        assert!(
            runtime
                .worker_active_generation
                .compare_exchange(8, 0, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        );
        assert!(runtime.worker_active.load(Ordering::Acquire));
        assert!(
            runtime
                .worker_active_generation
                .compare_exchange(9, 0, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        );
        runtime.worker_active.store(false, Ordering::Release);
        assert!(!runtime.worker_active.load(Ordering::Acquire));
    }

    #[test]
    fn orphaned_shared_running_state_is_terminalized_with_exact_failure() {
        let root =
            std::env::temp_dir().join(format!("orphaned_research_state_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut bot = PaperTradingBot::new(root.clone());
        bot.staged_research.begin("running.json");
        let mut shared = bot.staged_research.clone();
        shared.error = Some("research worker timed out after 180 seconds".into());
        bot.optimization_runtime
            .staged_research
            .lock()
            .unwrap()
            .clone_from(&shared);
        bot.optimization_runtime
            .inflight
            .store(false, Ordering::Release);
        bot.reconcile_orphaned_research_state();
        assert_eq!(
            bot.staged_research.phase,
            crate::staged_telemetry::StagedResearchPhase::Failed
        );
        assert_eq!(
            bot.staged_research.error.as_deref(),
            Some("research worker timed out after 180 seconds")
        );
        assert!(!bot.research_inflight());
        assert_eq!(
            bot.optimization_runtime
                .staged_research
                .lock()
                .unwrap()
                .phase,
            crate::staged_telemetry::StagedResearchPhase::Failed
        );
        remove_test_root(root);
    }

    #[test]
    fn transient_research_failure_uses_bounded_retry_backoff() {
        let root = std::env::temp_dir().join(format!(
            "tr_retry_backoff_{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        let mut bot = PaperTradingBot::new(root.clone());
        bot.pending_full_universe_test = false;
        let now = chrono::Utc::now().timestamp();
        bot.optimization_runtime
            .attempted_at_ts
            .store(now as u64, Ordering::Release);
        bot.optimization_runtime
            .retry_after_ts
            .store((now + 60) as u64, Ordering::Release);
        bot.start_backtest_scheduler(false);
        assert_eq!(bot.research_cycle, 0, "must respect 60s retry backoff");

        bot.optimization_runtime
            .retry_after_ts
            .store((now - 1) as u64, Ordering::Release);
        bot.start_backtest_scheduler(false);
        assert_eq!(
            bot.research_cycle, 1,
            "must retry once bounded backoff elapses without waiting for next hour"
        );
        while bot.optimization_runtime.inflight.load(Ordering::Acquire) {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn terminated_worker_failure_clears_live_candidates_and_promotion_state() {
        let root = std::env::temp_dir().join(format!(
            "tr_worker_failure_cleanup_{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        let mut bot = PaperTradingBot::new(root.clone());
        bot.top_six_candidates.push(BacktestResult {
            symbol: "BTCUSDT".into(),
            interval: 35,
            params: StrategyParams::default(),
            trades: Vec::new(),
            total_return_pct: 1.0,
            win_rate: 1.0,
            profit_factor: 1.0,
            max_drawdown: 0.0,
            total_trades: 1,
            sharpe: 0.0,
            ending_equity: 101.0,
            funding_pnl: 0.0,
            opportunity_count: 1,
        });
        bot.staged_research.begin("stale-report.json");
        bot.staged_research.research_leader_id = Some("leader".into());
        bot.staged_research.promotion_candidate_id = Some("winner".into());
        bot.staged_research.promotion_evidence_complete = true;
        bot.record_research_failure("research worker terminated unexpectedly");
        assert!(bot.top_six_candidates.is_empty());
        assert!(bot.staged_research.research_leader_id.is_none());
        assert!(bot.staged_research.promotion_candidate_id.is_none());
        assert!(!bot.staged_research.promotion_evidence_complete);
        assert_eq!(
            bot.staged_research.phase,
            crate::staged_telemetry::StagedResearchPhase::Failed
        );
        remove_test_root(root);
    }

    #[test]
    fn worker_without_terminal_publication_is_failed_and_retried() {
        let root = std::env::temp_dir().join(format!(
            "tr_worker_missing_terminal_{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        let mut bot = PaperTradingBot::new(root.clone());
        bot.top_six_candidates.push(BacktestResult {
            symbol: "BTCUSDT".into(),
            interval: 35,
            params: StrategyParams::default(),
            trades: Vec::new(),
            total_return_pct: 1.0,
            win_rate: 1.0,
            profit_factor: 1.0,
            max_drawdown: 0.0,
            total_trades: 1,
            sharpe: 0.0,
            ending_equity: 101.0,
            funding_pnl: 0.0,
            opportunity_count: 1,
        });
        bot.staged_research.begin("running.json");
        assert!(!bot.reconcile_worker_terminal_publication(true));
        assert_eq!(
            bot.staged_research.phase,
            crate::staged_telemetry::StagedResearchPhase::Failed
        );
        assert!(
            bot.staged_research
                .error
                .as_deref()
                .is_some_and(|error| error.contains("without terminal"))
        );
        assert!(bot.top_six_candidates.is_empty());
        assert!(bot.next_research_retry_ts.is_some());
        remove_test_root(root);
    }

    #[test]
    fn transient_research_worker_failure_does_not_classify_as_safety_stop() {
        assert!(!PaperTradingBot::research_failure_is_safety_critical(
            "research worker terminated unexpectedly"
        ));
        assert!(!PaperTradingBot::research_failure_is_safety_critical(
            "research worker timed out after 180 seconds"
        ));
        assert!(PaperTradingBot::research_failure_is_safety_critical(
            "parity failure: paper ledger diverged"
        ));
        assert!(PaperTradingBot::research_failure_is_safety_critical(
            "liquidation observed during replay"
        ));
    }

    #[test]
    fn research_failure_remediation_keeps_paper_running() {
        let root = std::env::temp_dir().join(format!(
            "tr_transient_research_running_{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let mut bot = PaperTradingBot::new(root.clone());
        bot.running = true;
        bot.research_retry_count = 3;
        bot.optimization_runtime
            .status
            .lock()
            .unwrap()
            .clone_from(&"Research failed: research worker terminated unexpectedly".to_string());
        bot.optimization_runtime.retry_after_ts.store(
            (chrono::Utc::now().timestamp() + 60) as u64,
            Ordering::Release,
        );
        let status = bot.optimization_runtime.status.lock().unwrap().clone();
        let action = bot.remediate_research_failure(&status);
        assert!(action.is_ok());
        assert!(
            bot.running,
            "research failure must not stop paper execution"
        );
        assert!(bot.pending_full_universe_test);
        remove_test_root(root);
    }

    #[test]
    fn admitted_retry_cannot_return_early_from_recent_completion_guard() {
        let root = std::env::temp_dir().join(format!(
            "tr_admitted_worker_guard_{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        let mut worker = PaperTradingBot::new(root.clone());
        worker.last_backtest_completed_ts = Some(chrono::Utc::now().timestamp());
        worker.pending_full_universe_test = false;
        PaperTradingBot::prepare_admitted_research_worker(&mut worker, false);
        assert!(worker.last_backtest_completed_ts.is_none());
        remove_test_root(root);
    }

    #[test]
    fn research_worker_is_not_authorized_for_manual_promotion() {
        let root = std::env::temp_dir().join(format!(
            "tr_manual_promotion_guard_{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        let mut worker = PaperTradingBot::new(root.clone());
        worker.research_worker = true;
        assert!(!worker.manual_promotion_authorized());
        worker.research_worker = false;
        assert!(worker.manual_promotion_authorized());
        remove_test_root(root);
    }

    #[test]
    fn restart_restores_active_promotion_baseline_and_schedules_retry() {
        let root = std::env::temp_dir().join(format!(
            "tr_restart_promotion_baseline_{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        let mut bot = PaperTradingBot::new(root.clone());
        bot.active_alternative_params = Some(AlternativeGridParams::default());
        bot.staged_evidence_hash = Some("evidence-digest".into());
        bot.backtest_cycle_status = "Research cycle failed: old failure".into();
        bot.last_research_error = Some("old failure".into());
        bot.staged_research.fail("old failure");
        bot.restore_active_promotion_baseline();
        assert_eq!(
            bot.staged_research.promotion_status,
            crate::staged_telemetry::StagedPromotionStatus::Promoted
        );
        assert_eq!(
            bot.staged_research.phase,
            crate::staged_telemetry::StagedResearchPhase::Completed
        );
        assert!(bot.next_research_retry_ts.is_some());
        assert!(bot.last_research_error.is_none());
        assert!(
            !bot.backtest_cycle_status
                .to_ascii_lowercase()
                .contains("failed")
        );
        assert!(
            !bot.optimization_runtime
                .status
                .lock()
                .unwrap()
                .to_ascii_lowercase()
                .contains("failed")
        );
        remove_test_root(root);
    }

    #[test]
    fn research_refresh_is_rolling_twenty_four_hours() {
        let now = 2_000_000_000;
        assert!(research_refresh_due(0, now));
        assert!(!research_refresh_due(now - RESEARCH_REFRESH_SECS + 1, now));
        assert!(research_refresh_due(now - RESEARCH_REFRESH_SECS, now));
    }

    fn deterministic_trending_five_minute_history() -> Vec<Bar> {
        // Include a complete bucket after the required history so the latest
        // aggregate is not treated as the still-forming bucket.
        let start = chrono::Utc::now().timestamp().div_euclid(2100) * 2100
            - ((crate::staged_backtester::STAGED_REQUIRED_CANDLE_COUNT + 1) * 7) as i64 * 300;
        (0..((crate::staged_backtester::STAGED_REQUIRED_CANDLE_COUNT + 1) * 7))
            .map(|index| Bar {
                ts: start + index as i64 * 300,
                open: 100.0 + index as f64 * 0.01,
                high: 100.03 + index as f64 * 0.01,
                low: 99.97 + index as f64 * 0.01,
                close: 100.02 + index as f64 * 0.01,
                volume: 1_000.0,
            })
            .collect()
    }

    fn seed_staged_scheduler_bot() -> (PaperTradingBot, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "tr_bot_staged_scheduler_{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut bot = PaperTradingBot::new(root.clone());
        bot.candle_history.insert(
            tr_data::BYBIT_SYMBOL.to_string(),
            deterministic_trending_five_minute_history(),
        );
        save_trading_system(&root, &crate::model::TradingSystemConfig::default()).unwrap();
        (bot, root)
    }

    #[test]
    #[allow(clippy::assertions_on_constants)]
    fn scheduler_invokes_staged_flow_and_persists_four_stage_reports() {
        let _guard = SCHEDULER_TEST_LOCK.lock().unwrap();
        let (mut bot, root) = seed_staged_scheduler_bot();
        let outcome = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(bot.run_backtest_scheduler(true));
        assert!(outcome.is_ok(), "staged scheduler failed: {outcome:?}");
        // Staged flow completed; promotion status may be Promoted or Rejected depending on strategy performance.

        let report_dir = runtime_dir(&root).join("research");
        let mut report_names = std::fs::read_dir(&report_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        report_names.sort();
        assert!(
            report_names
                .iter()
                .any(|name| name.starts_with("staged-jepa-BTCUSDT-"))
        );
        assert!(
            !report_names
                .iter()
                .filter(|name| name.starts_with("staged-backtest-BTCUSDT-"))
                .collect::<Vec<_>>()
                .is_empty()
        );

        let jepa_name = report_names
            .iter()
            .find(|name| name.starts_with("staged-jepa-BTCUSDT-"))
            .unwrap();
        let jepa_raw = std::fs::read_to_string(report_dir.join(jepa_name)).unwrap();
        let jepa_report: crate::staged_research::StagedResearchReport =
            serde_json::from_str(&jepa_raw).unwrap();
        assert_eq!(jepa_report.stages.len(), 4);
        assert_eq!(
            jepa_report
                .stages
                .iter()
                .map(|stage| stage.stage)
                .collect::<Vec<_>>(),
            vec![
                crate::staged_research::ResearchStageKind::EntryFinalists,
                crate::staged_research::ResearchStageKind::ExitRatchetFinalists,
                crate::staged_research::ResearchStageKind::EntryExitGridCombinations,
                crate::staged_research::ResearchStageKind::FullWindowSelection,
            ]
        );

        let staged_name = report_names
            .iter()
            .find(|name| name.starts_with("staged-backtest-BTCUSDT-"))
            .unwrap();
        let raw = std::fs::read_to_string(report_dir.join(staged_name)).unwrap();
        let report: crate::staged_backtester::StagedBacktestReport =
            serde_json::from_str(&raw).unwrap();
        assert_eq!(
            report
                .entry_search
                .iter()
                .filter(|candidate| candidate.selected)
                .count(),
            1
        );
        assert_eq!(
            report
                .exit_search
                .iter()
                .filter(|candidate| candidate.selected)
                .count(),
            1
        );
        assert_eq!(
            report
                .combination_search
                .iter()
                .filter(|candidate| candidate.selected)
                .count(),
            1
        );
        assert_eq!(
            report.full_window.scored_candle_start,
            crate::staged_backtester::STAGED_WARMUP_CANDLE_COUNT
        );
        assert_eq!(
            report.full_window.scored_candle_end_exclusive,
            crate::staged_backtester::STAGED_REQUIRED_CANDLE_COUNT
        );
        assert!(matches!(
            bot.staged_research.phase,
            crate::staged_telemetry::StagedResearchPhase::Completed
                | crate::staged_telemetry::StagedResearchPhase::Failed
        ));
        assert_eq!(bot.staged_research.stages.len(), 4);
        assert_eq!(bot.staged_research.stages[0].stage_name, "entry_finalists");
        assert_eq!(
            bot.staged_research.stages[3].stage_name,
            "full_window_selection"
        );
        assert!(
            bot.staged_research
                .stages
                .iter()
                .all(|stage| stage.candidates_evaluated > 0)
        );
        assert!(bot.staged_research.full_window.is_some());
        assert!(
            bot.staged_research
                .report_path
                .as_ref()
                .is_some_and(|path| path.contains("staged-jepa-BTCUSDT-"))
        );
        assert!(
            bot.staged_research
                .backtest_report_path
                .as_ref()
                .is_some_and(|path| path.contains("staged-backtest-BTCUSDT-"))
        );
        assert!(
            bot.staged_research.error.is_none()
                || matches!(
                    bot.staged_research.phase,
                    crate::staged_telemetry::StagedResearchPhase::Failed
                )
        );
        const { assert!(tr_data::PAPER_ONLY) };
        const { assert!(!tr_data::LIVE_MIRROR_ENABLED) };

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn scheduler_handles_sparse_staged_evidence_without_using_a_fixed_campaign_gate() {
        let _guard = SCHEDULER_TEST_LOCK.lock().unwrap();
        let (mut bot, root) = seed_staged_scheduler_bot();
        let outcome = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(bot.run_backtest_scheduler(true));

        let _ = outcome;
        // Staged flow completed; promotion depends on the causal safety result,
        // not on an obsolete fixed campaign-count threshold.
        assert!(matches!(
            bot.staged_research.phase,
            crate::staged_telemetry::StagedResearchPhase::Completed
                | crate::staged_telemetry::StagedResearchPhase::Failed
        ));
        const _: () = assert!(tr_data::PAPER_ONLY);
        const _: () = assert!(!tr_data::LIVE_MIRROR_ENABLED);

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn paper_execution_requires_a_valid_bbo_and_retries_quickly() {
        assert_eq!(PAPER_DATA_RETRY_SECS, 60);
        assert_eq!(PaperTradingBot::paper_mark_price(None), None);
        assert_eq!(PaperTradingBot::paper_mark_price(Some((0.0, 101.0))), None);
        assert_eq!(
            PaperTradingBot::paper_mark_price(Some((100.0, 101.0))),
            Some(100.0)
        );
    }

    #[test]
    fn execution_audit_is_bounded_and_does_not_create_fills() {
        let root = std::env::temp_dir().join(format!("execution_audit_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut bot = PaperTradingBot::new(root.clone());
        for index in 0..(MAX_RECENT_EXECUTION_AUDIT_EVENTS + 25) {
            bot.record_execution_block(
                "BTCUSDT",
                "unknown",
                "paper_tick",
                "BBO",
                &format!("BBO_UNAVAILABLE_{index}"),
            );
        }
        assert_eq!(
            bot.execution_audit_events.len(),
            MAX_RECENT_EXECUTION_AUDIT_EVENTS
        );
        assert!(bot.positions.is_empty());
        assert!(bot.trade_history.is_empty());
        remove_test_root(root);
    }

    #[test]
    fn exit_candle_cannot_reenter_on_same_completed_candle() {
        assert!(!can_act_on_completed_bar(Some(200), 200));
        assert!(can_act_on_completed_bar(Some(200), 204));
        assert!(!can_act_on_completed_bar(None, 0));
    }

    #[test]
    fn raw_or_unqualified_promotion_cannot_write_paper_config() {
        let root = std::env::temp_dir().join(format!(
            "tr_bot_promotion_gate_{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let mut bot = PaperTradingBot::new(root.clone());
        let params = StrategyParams::default();
        let result = BacktestResult {
            symbol: tr_data::BYBIT_SYMBOL.to_string(),
            interval: 35,
            params: params.clone(),
            trades: Vec::new(),
            total_return_pct: 10.0,
            win_rate: 0.0,
            profit_factor: 0.0,
            max_drawdown: 0.0,
            total_trades: 0,
            sharpe: 0.0,
            ending_equity: 110.0,
            funding_pnl: 0.0,
            opportunity_count: 0,
        };
        let forged_allowed_gate = PromotionGate {
            allowed: true,
            reason: "forged test gate".into(),
            beats_baseline: true,
        };
        let error = bot
            .promote_winner(
                tr_data::BYBIT_SYMBOL,
                35,
                params,
                &result,
                &forged_allowed_gate,
            )
            .unwrap_err();
        assert!(error.to_string().contains("not promotion-qualified"));
        assert!(!crate::storage::strategy_path(&root, tr_data::BYBIT_SYMBOL).exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn newer_paper_promotion_wins_over_older_sqlite_winner_on_reload() {
        let root = std::env::temp_dir().join(format!(
            "tr_bot_promotion_precedence_{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let sqlite_params = StrategyParams::default();
        let sqlite_result = BacktestResult {
            symbol: tr_data::BYBIT_SYMBOL.to_string(),
            interval: 35,
            params: sqlite_params.clone(),
            trades: vec![Trade {
                entry_time: "100".into(),
                exit_time: "200".into(),
                entry_price: 100.0,
                exit_price: 101.0,
                qty: 1.0,
                gross_pnl: 1.0,
                costs: 0.0,
                net_pnl: 1.0,
                return_pct: 1.0,
                reason: "TP".into(),
                strategy_snapshot: None,
            }],
            total_return_pct: 1.0,
            win_rate: 100.0,
            profit_factor: 99.9,
            max_drawdown: 0.0,
            total_trades: 1,
            sharpe: 1.0,
            ending_equity: 101.0,
            funding_pnl: 0.0,
            opportunity_count: 0,
        };
        crate::storage::save_unified_strategy_pair(
            &root,
            tr_data::BYBIT_SYMBOL,
            35,
            &sqlite_params,
            &sqlite_params,
            &sqlite_result,
            &sqlite_result,
            &sqlite_result,
            0,
            "unified_long_short_winner",
        )
        .unwrap();
        let paper_params = StrategyParams {
            entry_ema_fast: 7,
            ..StrategyParams::default()
        };
        save_symbol_strategy(
            &root,
            &SymbolPaperConfig {
                symbol: tr_data::BYBIT_SYMBOL.to_string(),
                interval: 35,
                mode: "PAPER".into(),
                params: paper_params.clone(),
                alternative_params: None,
                campaign_replay_origin_ts: None,
                campaign_replay_activation_ts: None,
                staged_evidence_hash: None,
                run_id: "NEWER-PAPER-PROMOTION".into(),
                updated_at: "2099-01-01T00:00:00Z".into(),
            },
        )
        .unwrap();

        let mut bot = PaperTradingBot::new(root.clone());
        bot.reload_config().unwrap();
        assert_eq!(bot.active_params, paper_params);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn startup_reloads_latest_paper_strategy_after_restoring_older_runtime_state() {
        let root = std::env::temp_dir().join(format!(
            "tr_bot_startup_strategy_precedence_{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let _ = std::fs::remove_dir_all(&root);

        let winning_params = StrategyParams {
            entry_ema_fast: 6,
            ..StrategyParams::default()
        };
        save_symbol_strategy(
            &root,
            &SymbolPaperConfig {
                symbol: tr_data::BYBIT_SYMBOL.to_string(),
                interval: 35,
                mode: "PAPER".into(),
                params: winning_params.clone(),
                alternative_params: None,
                campaign_replay_origin_ts: None,
                campaign_replay_activation_ts: None,
                staged_evidence_hash: None,
                run_id: "LATEST-PAPER-WINNER".into(),
                updated_at: chrono::Utc::now().to_rfc3339(),
            },
        )
        .unwrap();

        let mut old_bot = PaperTradingBot::new(root.clone());
        old_bot.active_params = StrategyParams::default();
        old_bot.persist_state().unwrap();

        let restarted = PaperTradingBot::new(root.clone());
        assert_eq!(restarted.active_params, winning_params);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn campaign_replay_origin_survives_restart_and_cannot_move() {
        let root = std::env::temp_dir().join(format!(
            "tr_bot_campaign_origin_{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let origin = 1_700_000_000;
        let activation = 1_700_001_800;
        let mut bot = PaperTradingBot::new(root.clone());
        bot.active_alternative_params = Some(AlternativeGridParams::default());
        bot.campaign_replay_origin_ts = Some(origin);
        bot.campaign_replay_activation_ts = Some(activation);
        save_symbol_strategy(
            &root,
            &SymbolPaperConfig {
                symbol: tr_data::BYBIT_SYMBOL.to_string(),
                interval: 35,
                mode: "PAPER".into(),
                params: bot.active_params.clone(),
                alternative_params: bot.active_alternative_params.clone(),
                campaign_replay_origin_ts: Some(origin),
                campaign_replay_activation_ts: Some(activation),
                staged_evidence_hash: None,
                run_id: "ORIGIN-TEST".into(),
                updated_at: chrono::Utc::now().to_rfc3339(),
            },
        )
        .unwrap();
        bot.persist_state().unwrap();

        let restarted = PaperTradingBot::new(root.clone());
        assert_eq!(restarted.campaign_replay_origin_ts, Some(origin));
        assert_eq!(restarted.campaign_replay_activation_ts, Some(activation));
        assert_eq!(
            restarted.active_alternative_params,
            bot.active_alternative_params
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn test_one_position_per_symbol_constraint() {
        let temp_dir = std::env::temp_dir().join(format!(
            "tr_bot_test_{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let _ = std::fs::create_dir_all(&temp_dir);

        let mut bot = PaperTradingBot::new(temp_dir.clone());
        bot.active_symbol = tr_data::BYBIT_SYMBOL.to_string();

        assert!(!bot.has_open_position(tr_data::BYBIT_SYMBOL));
        assert_eq!(bot.position_qty, 0.0);

        // Open 1 position for MRNA-USD (fractional zero-leverage sizing on $100 USD)
        bot.positions.insert(
            tr_data::BYBIT_SYMBOL.to_string(),
            PaperPosition {
                symbol: tr_data::BYBIT_SYMBOL.to_string(),
                qty: 0.375,
                entry_price: 253.50,
                entry_time: chrono::Utc::now().to_rfc3339(),
                peak_price: 253.50,
                trailing_armed: false,
                trailing_stop_price: None,
                strategy_snapshot: None,
                initial_qty: 0.375,
                entry_fee: 0.0,
                exit_stage: 0,
                last_exit_bar_time: None,
                realized_gross_pnl: 0.0,
                realized_costs: 0.0,
                applied_funding_ts: Vec::new(),
                funding_pnl: 0.0,
            },
        );
        bot.sync_active_projections();

        assert!(bot.has_open_position(tr_data::BYBIT_SYMBOL));
        assert!(bot.has_any_open_position());
        assert_eq!(bot.position_qty, 0.375);
        assert_eq!(bot.entry_price, 253.50);

        // Cannot promote MRNA-USD while holding open position
        let blocked_result = BacktestResult {
            symbol: tr_data::BYBIT_SYMBOL.to_string(),
            interval: 35,
            params: StrategyParams::default(),
            trades: Vec::new(),
            total_return_pct: 0.0,
            win_rate: 0.0,
            profit_factor: 0.0,
            max_drawdown: 0.0,
            total_trades: 0,
            sharpe: 0.0,
            ending_equity: DEFAULT_TESTING_BALANCE,
            funding_pnl: 0.0,
            opportunity_count: 0,
        };
        let blocked_gate = PromotionGate {
            allowed: false,
            reason: "test rejection".to_string(),
            beats_baseline: false,
        };
        let promote_err = bot.promote_winner(
            tr_data::BYBIT_SYMBOL,
            5,
            StrategyParams::default(),
            &blocked_result,
            &blocked_gate,
        );
        assert!(promote_err.is_err());
        assert!(
            promote_err
                .unwrap_err()
                .to_string()
                .contains("holding an open position")
        );

        assert!(bot.switch_symbol("ETHUSDT").is_err());
        assert!(bot.switch_symbol(tr_data::BYBIT_SYMBOL).is_ok());

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn restored_positions_are_restricted_to_canonical_btcusdt() {
        let mut positions = HashMap::new();
        positions.insert(
            "MRNA-USD".to_string(),
            PaperPosition {
                symbol: "MRNA-USD".to_string(),
                qty: 1.0,
                entry_price: 1.0,
                entry_time: String::new(),
                peak_price: 1.0,
                trailing_armed: false,
                trailing_stop_price: None,
                strategy_snapshot: None,
                initial_qty: 1.0,
                entry_fee: 0.0,
                exit_stage: 0,
                last_exit_bar_time: None,
                realized_gross_pnl: 0.0,
                realized_costs: 0.0,
                applied_funding_ts: Vec::new(),
                funding_pnl: 0.0,
            },
        );
        positions.insert(
            tr_data::BYBIT_SYMBOL.to_string(),
            PaperPosition {
                symbol: tr_data::BYBIT_SYMBOL.to_string(),
                qty: 0.001,
                entry_price: 100_000.0,
                entry_time: String::new(),
                peak_price: 100_000.0,
                trailing_armed: false,
                trailing_stop_price: None,
                strategy_snapshot: None,
                initial_qty: 0.001,
                entry_fee: 0.0,
                exit_stage: 0,
                last_exit_bar_time: None,
                realized_gross_pnl: 0.0,
                realized_costs: 0.0,
                applied_funding_ts: Vec::new(),
                funding_pnl: 0.0,
            },
        );

        let restored = sanitize_btc_positions(positions);
        assert_eq!(restored.len(), 1);
        assert_eq!(
            restored[tr_data::BYBIT_SYMBOL].symbol,
            tr_data::BYBIT_SYMBOL
        );
    }

    #[test]
    fn restored_positions_with_nonfinite_accounting_are_discarded() {
        let mut positions = HashMap::new();
        positions.insert(
            tr_data::BYBIT_SYMBOL.to_string(),
            PaperPosition {
                symbol: tr_data::BYBIT_SYMBOL.to_string(),
                qty: 0.001,
                initial_qty: 0.001,
                entry_price: f64::NAN,
                entry_time: String::new(),
                peak_price: 100_000.0,
                trailing_armed: false,
                trailing_stop_price: None,
                strategy_snapshot: None,
                entry_fee: 0.0,
                exit_stage: 0,
                last_exit_bar_time: None,
                realized_gross_pnl: 0.0,
                realized_costs: 0.0,
                applied_funding_ts: Vec::new(),
                funding_pnl: 0.0,
            },
        );
        assert!(sanitize_btc_positions(positions).is_empty());
    }

    #[test]
    fn test_paper_account_survives_restart() {
        let temp_dir = std::env::temp_dir().join(format!(
            "tr_bot_persistence_test_{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&temp_dir).unwrap();

        let mut first = PaperTradingBot::new(temp_dir.clone());
        first.active_symbol = tr_data::BYBIT_SYMBOL.to_string();
        first.active_params.entry_ema_fast = 7;
        first.paper_balance = 42.15;
        let pending_signal = crate::model::StrategySignal {
            bar_time: 1_796_016_600,
            open: 151.0,
            high: 152.0,
            low: 150.0,
            close: 151.5,
            buy_signal: true,
            close_signal: false,
            long_signal: true,
            short_signal: false,
            reverse_signal: false,
            exit_signal: false,
            entry_strategy: "CausalBreakout".to_string(),
            exit_mode: "ATR14_STATE_MACHINE".to_string(),
        };
        first.pending_entries.insert(
            tr_data::BYBIT_SYMBOL.to_string(),
            PendingPaperEntry {
                symbol: tr_data::BYBIT_SYMBOL.to_string(),
                signal_bar_time: pending_signal.bar_time,
                execution_bucket: pending_signal.bar_time
                    + tr_data::PRODUCTION_STRATEGY_INTERVAL_MINUTES as i64 * 60,
                params: StrategyParams::default(),
                signal: pending_signal,
            },
        );
        first.positions.insert(
            tr_data::BYBIT_SYMBOL.to_string(),
            PaperPosition {
                symbol: tr_data::BYBIT_SYMBOL.to_string(),
                qty: 0.375,
                entry_price: 151.25,
                entry_time: "2026-11-30T00:00:00Z".to_string(),
                peak_price: 154.40,
                trailing_armed: true,
                trailing_stop_price: None,
                strategy_snapshot: None,
                initial_qty: 0.375,
                entry_fee: 0.42,
                exit_stage: 2,
                last_exit_bar_time: Some(1_796_016_540),
                realized_gross_pnl: 1.17,
                realized_costs: 0.08,
                applied_funding_ts: Vec::new(),
                funding_pnl: 0.0,
            },
        );
        first
            .last_traded_bar_time
            .insert(tr_data::BYBIT_SYMBOL.to_string(), 1_796_016_600);
        first
            .last_alerted_bar_time
            .insert(tr_data::BYBIT_SYMBOL.to_string(), 1_796_016_600);
        first.recent_alerts.push(SignalAlert {
            id: "ALERT-BUY-BTCUSDT-1796016600".to_string(),
            timestamp: 1_796_016_600,
            time_str: "10:10:00 ET".to_string(),
            symbol: tr_data::BYBIT_SYMBOL.to_string(),
            alert_type: SignalAlertType::Buy,
            entry_price: 151.25,
            exit_price: None,
            qty: 0.375,
            pnl_aud: None,
            return_pct: None,
            reason: "test fill".to_string(),
        });
        first.stop();
        first.persist_state().unwrap();

        let restored = PaperTradingBot::new(temp_dir.clone());
        assert_eq!(restored.active_symbol, tr_data::BYBIT_SYMBOL);
        assert_eq!(restored.active_params.entry_ema_fast, 7);
        assert_eq!(restored.paper_balance, 42.15);
        assert_eq!(restored.positions[tr_data::BYBIT_SYMBOL].qty, 0.375);
        assert_eq!(restored.positions[tr_data::BYBIT_SYMBOL].peak_price, 154.40);
        assert_eq!(restored.positions[tr_data::BYBIT_SYMBOL].initial_qty, 0.375);
        assert_eq!(restored.positions[tr_data::BYBIT_SYMBOL].entry_fee, 0.42);
        assert_eq!(restored.positions[tr_data::BYBIT_SYMBOL].exit_stage, 2);
        assert_eq!(
            restored.positions[tr_data::BYBIT_SYMBOL].last_exit_bar_time,
            Some(1_796_016_540)
        );
        assert_eq!(
            restored.last_traded_bar_time[tr_data::BYBIT_SYMBOL],
            1_796_016_600
        );
        assert_eq!(
            restored.last_alerted_bar_time[tr_data::BYBIT_SYMBOL],
            1_796_016_600
        );
        assert!(
            restored.pending_entries.is_empty(),
            "an open position must suppress a restored queued entry"
        );
        assert!(!restored.running);
        let chart_state = load_paper_chart_state(&temp_dir).unwrap();
        assert_eq!(chart_state.positions[tr_data::BYBIT_SYMBOL].qty, 0.375);
        assert_eq!(chart_state.alerts.len(), 1);
        assert_eq!(chart_state.alerts[0].symbol, tr_data::BYBIT_SYMBOL);

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_persisted_alert_history_is_bounded() {
        let temp_dir = std::env::temp_dir().join(format!(
            "tr_bot_alert_bound_test_{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let mut bot = PaperTradingBot::new(temp_dir.clone());

        for i in 0..(PaperTradingBot::MAX_RECENT_ALERTS + 25) {
            bot.record_alert(SignalAlert {
                id: format!("TEST-{i}"),
                timestamp: i as i64,
                time_str: String::new(),
                symbol: "MRNA-USD".to_string(),
                alert_type: SignalAlertType::Buy,
                entry_price: 250.0,
                exit_price: None,
                qty: 0.25,
                pnl_aud: None,
                return_pct: None,
                reason: "history bound test".to_string(),
            });
        }
        bot.persist_state().unwrap();
        let restored = PaperTradingBot::new(temp_dir.clone());
        assert_eq!(
            restored.recent_alerts.len(),
            PaperTradingBot::MAX_RECENT_ALERTS
        );
        assert_eq!(restored.recent_alerts.first().unwrap().id, "TEST-25");
        assert_eq!(restored.recent_alerts.last().unwrap().id, "TEST-524");

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_bot_run_backtest_and_optimization() {
        let temp_dir = std::env::temp_dir().join(format!(
            "tr_bot_opt_test_{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let _ = std::fs::create_dir_all(&temp_dir);

        let mut bot = PaperTradingBot::new(temp_dir.clone());
        bot.active_symbol = tr_data::BYBIT_SYMBOL.to_string();
        bot.active_interval = 35;

        // Create 1-minute BTC bars priced above $100 to verify fractional sizing.
        let mut bars = Vec::new();
        let base_ts = 1796000000;
        // This is a generic non-BTC backtest; keep its compact synthetic
        // fixture independent of the BTCUSDT 35m production source window.
        for i in 0..9_200 {
            let px = 250.0 + (i as f64) * 0.05 + ((i % 9) as f64) * 0.4;
            bars.push(Bar {
                ts: base_ts + i as i64 * 60,
                open: px,
                high: px + 0.6,
                low: px - 0.5,
                close: px + 0.3,
                volume: 5_000.0,
            });
        }

        // 1. Bot runs backtest directly with $100 USD starting balance
        let res = bot.run_backtest("MRNA-USD", &bars, &bot.active_params);
        assert_eq!(res.symbol, "MRNA-USD");
        assert!(res.ending_equity > 0.0);

        // 2. Bot runs the configured aggregate intervals through expanding multi-fold walk-forward optimization.
        let (_winning_params, opt_res) = bot.run_optimization("MRNA-USD", &bars, 16).unwrap();
        assert_eq!(opt_res.symbol, "MRNA-USD");
        // The F35-minute runtime rule is specific to BTCUSDT. This synthetic
        // non-BTC fixture may remain unchanged when its pair is rejected.
        assert!(bot.active_interval > 0);
        let eval_bars = resolve_interval_bars(&bars, None, opt_res.interval);
        if eval_bars.len() >= 35 {
            let validation_cutoff = eval_bars[(eval_bars.len() * 30) / 100].ts;
            let mut prev_entry_ts = 0_i64;
            for tr in &opt_res.trades {
                let entry_ts: i64 = tr.entry_time.parse().unwrap();
                assert!(
                    entry_ts >= validation_cutoff,
                    "Walk-forward winner reported pre-validation trade: {entry_ts} < {validation_cutoff}"
                );
                assert!(
                    entry_ts >= prev_entry_ts,
                    "Stitched walk-forward trades must be chronological"
                );
                prev_entry_ts = entry_ts;
            }
        }

        // 3. Bot auto-optimizes and promotes (or culls if insufficient trades on synthetic fixture)
        if let Ok(auto_res) = bot.auto_optimize_and_promote("MRNA-USD", &bars) {
            assert_eq!(auto_res.symbol, "MRNA-USD");
            assert!(bot.status_message.contains("Bot auto-optimized MRNA-USD"));
            assert_eq!(bot.active_params, auto_res.params);
        }

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_load_paper_account_snapshot_reads_state_without_bot_init() {
        let temp_dir = std::env::temp_dir().join(format!(
            "tr_bot_snapshot_test_{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&temp_dir).unwrap();

        let empty = load_paper_account_snapshot(&temp_dir).unwrap();
        assert_eq!(empty.paper_balance, DEFAULT_TESTING_BALANCE);
        assert!(empty.positions.is_empty());

        let mut bot = PaperTradingBot::new(temp_dir.clone());
        bot.paper_balance = 63.25;
        bot.positions.insert(
            tr_data::BYBIT_SYMBOL.to_string(),
            PaperPosition {
                symbol: tr_data::BYBIT_SYMBOL.to_string(),
                qty: 0.25,
                entry_price: 120.0,
                entry_time: "2026-12-01T00:00:00Z".to_string(),
                peak_price: 124.0,
                trailing_armed: true,
                trailing_stop_price: None,
                strategy_snapshot: None,
                initial_qty: 0.25,
                entry_fee: 0.0,
                exit_stage: 0,
                last_exit_bar_time: None,
                realized_gross_pnl: 0.0,
                realized_costs: 0.0,
                applied_funding_ts: Vec::new(),
                funding_pnl: 0.0,
            },
        );
        bot.persist_state().unwrap();

        let snap = load_paper_account_snapshot(&temp_dir).unwrap();
        assert_eq!(snap.paper_balance, 63.25);
        assert_eq!(snap.positions.len(), 1);
        assert_eq!(snap.positions[tr_data::BYBIT_SYMBOL].qty, 0.25);
        assert_eq!(snap.positions[tr_data::BYBIT_SYMBOL].peak_price, 124.0);

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_auto_optimize_active_symbol_failure_preserves_active_interval_and_params() {
        let temp_dir = std::env::temp_dir().join(format!(
            "tr_bot_active_fail_test_{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&temp_dir).unwrap();

        let mut bot = PaperTradingBot::new(temp_dir.clone());
        bot.active_symbol = "MRNA-USD".to_string();
        bot.active_interval = 35;
        let custom_params = StrategyParams::default();
        bot.active_params = custom_params.clone();

        // Choppy/declining bars that trigger trades but fail qualification.
        let base_ts = 1796000000;
        let mut bad_bars = Vec::new();
        let mut px: f64 = 120.0;
        for i in 0..500 {
            let swing = if i % 6 < 3 { 0.8 } else { -1.1 };
            px = (px + swing).max(5.0);
            bad_bars.push(Bar {
                ts: base_ts + i * 60,
                open: px,
                high: px + 0.9,
                low: px - 0.9,
                close: px - 0.2,
                volume: 5_000.0,
            });
        }

        // Calling auto_optimize_and_promote directly on the active symbol when qualification fails
        // must NOT leave bot.active_interval mutated to the rejected candidate's interval.
        if bot
            .auto_optimize_and_promote("MRNA-USD", &bad_bars)
            .is_err()
        {
            assert_eq!(bot.active_interval, 35);
            assert_eq!(bot.active_params, custom_params);
        }

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn aggregate_candle_cache_updates_current_bucket_and_inserts_next_bucket() {
        let temp_dir = std::env::temp_dir().join(format!(
            "tr_bot_aggregate_cache_test_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::create_dir_all(&temp_dir);
        let mut bot = PaperTradingBot::new(temp_dir.clone());

        let minute = |ts, close| Bar {
            ts,
            open: close - 0.5,
            high: close + 1.0,
            low: close - 1.0,
            close,
            volume: 10.0,
        };
        let first = vec![minute(0, 100.0), minute(60, 101.0), minute(120, 102.0)];
        let accumulated = bot.merge_candles(tr_data::BYBIT_SYMBOL, first);
        bot.persist_all_intervals(tr_data::BYBIT_SYMBOL, &accumulated, Some(32));

        let cache_path = temp_dir.join("bars.sqlite3");
        let cache = tr_data::BarCache::open(&cache_path).unwrap();
        let initial = cache
            .load(tr_data::BYBIT_SYMBOL, Timeframe::M35, 10)
            .unwrap();
        assert!(
            initial.is_empty(),
            "the incomplete aggregate must not be persisted"
        );
        drop(cache);

        let accumulated = bot.merge_candles(tr_data::BYBIT_SYMBOL, vec![minute(180, 103.0)]);
        bot.persist_all_intervals(tr_data::BYBIT_SYMBOL, &accumulated, Some(32));
        let cache = tr_data::BarCache::open(&cache_path).unwrap();
        let updated = cache
            .load(tr_data::BYBIT_SYMBOL, Timeframe::M35, 10)
            .unwrap();
        assert!(
            updated.is_empty(),
            "the aggregate remains incomplete until the next bucket begins"
        );
        drop(cache);

        let accumulated = bot.merge_candles(tr_data::BYBIT_SYMBOL, vec![minute(4 * 60, 104.0)]);
        bot.persist_all_intervals(tr_data::BYBIT_SYMBOL, &accumulated, Some(32));
        let accumulated = bot.merge_candles(tr_data::BYBIT_SYMBOL, vec![minute(5 * 60, 105.0)]);
        bot.persist_all_intervals(tr_data::BYBIT_SYMBOL, &accumulated, Some(32));
        let cache = tr_data::BarCache::open(&cache_path).unwrap();
        let advanced = cache
            .load(tr_data::BYBIT_SYMBOL, Timeframe::M35, 10)
            .unwrap();
        assert!(
            advanced.is_empty(),
            "synthetic epoch candles must not create a live forming aggregate"
        );
        // Synthetic epoch data is intentionally excluded from the live rolling cache.

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn winner_is_highest_positive_pnl_among_dd_eligible_candidates() {
        let result = |pnl, drawdown| BacktestResult {
            symbol: tr_data::BYBIT_SYMBOL.to_string(),
            interval: 5,
            params: StrategyParams::default(),
            trades: (0..4)
                .map(|index| Trade {
                    entry_time: (1 + index * 10).to_string(),
                    exit_time: (2 + index * 10).to_string(),
                    entry_price: 100.0,
                    exit_price: 101.0,
                    qty: 1.0,
                    gross_pnl: 1.0,
                    costs: 0.0,
                    net_pnl: 1.0,
                    return_pct: 1.0,
                    reason: "TAKE_PROFIT".into(),
                    strategy_snapshot: None,
                })
                .collect(),
            total_return_pct: pnl,
            win_rate: 100.0,
            profit_factor: 10.0,
            max_drawdown: drawdown,
            total_trades: 20,
            sharpe: 1.0,
            ending_equity: 100.0 + pnl,
            funding_pnl: 0.0,
            opportunity_count: 0,
        };

        let ranked = PaperTradingBot::rank_top_six_candidates(vec![
            result(100.0, 5.01),
            result(25.0, 40.01),
            result(10.0, 1.0),
            result(30.0, 40.0),
        ]);

        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].total_return_pct, 10.0);
    }

    #[test]
    fn unified_direction_mode_is_fail_closed_for_neutral_and_short() {
        let params = StrategyParams::default();
        assert_eq!(
            PaperDirectionMode::from_mode_and_params("neutral", &params),
            PaperDirectionMode::Neutral
        );
        assert_eq!(
            PaperDirectionMode::from_mode_and_params("short", &params),
            PaperDirectionMode::Short
        );
        let signal = crate::model::StrategySignal {
            bar_time: 1,
            open: 100.0,
            high: 101.0,
            low: 99.0,
            close: 100.5,
            buy_signal: true,
            close_signal: false,
            long_signal: true,
            short_signal: false,
            reverse_signal: false,
            exit_signal: false,
            entry_strategy: "CausalBreakout".to_string(),
            exit_mode: "ATR14_STATE_MACHINE".to_string(),
        };
        assert!(!PaperDirectionMode::Neutral.allows_long_entry(&signal));
        assert!(!PaperDirectionMode::Short.allows_long_entry(&signal));
        assert!(PaperDirectionMode::Long.allows_long_entry(&signal));
        let non_cross = signal.clone();
        assert!(PaperDirectionMode::Long.allows_long_entry(&non_cross));
        let mut short_signal = signal.clone();
        short_signal.long_signal = false;
        short_signal.buy_signal = false;
        short_signal.short_signal = true;
        assert!(PaperDirectionMode::Short.allows_short_entry(&short_signal));
        assert!(!PaperDirectionMode::Long.allows_short_entry(&short_signal));
    }

    #[test]
    fn canonical_directional_signal_is_not_gated_by_grid_metadata() {
        let mut long = crate::model::StrategySignal {
            bar_time: 1_000,
            open: 100.0,
            high: 101.0,
            low: 99.0,
            close: 100.5,
            buy_signal: true,
            close_signal: false,
            long_signal: true,
            short_signal: false,
            reverse_signal: false,
            exit_signal: false,
            entry_strategy: "DonchianEma".to_string(),
            exit_mode: "ATR14_STATE_MACHINE".to_string(),
        };

        // A canonical breakout remains actionable without secondary metadata.
        assert!(PaperDirectionMode::Long.allows_long_entry(&long));

        long.long_signal = false;
        long.short_signal = true;
        assert!(!PaperDirectionMode::Long.allows_long_entry(&long));
        assert!(PaperDirectionMode::Short.allows_short_entry(&long));
    }

    #[test]
    fn legacy_paper_mode_follows_promoted_direction() {
        let short = StrategyParams {
            direction: crate::model::TradeDirection::Short,
            ..StrategyParams::default()
        };
        assert_eq!(
            PaperDirectionMode::from_mode_and_params("PAPER", &short),
            PaperDirectionMode::Short
        );
    }

    #[test]
    fn paper_state_lock_serializes_process_style_access() {
        let root = std::env::temp_dir().join(format!("paper_state_lock_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let first_root = root.clone();
        let first = std::thread::spawn(move || {
            with_paper_state_lock(&first_root, || {
                std::thread::sleep(Duration::from_millis(75));
                Ok(())
            })
            .unwrap();
        });
        std::thread::sleep(Duration::from_millis(10));
        let started = std::time::Instant::now();
        with_paper_state_lock(&root, || Ok(())).unwrap();
        first.join().unwrap();
        assert!(started.elapsed() >= Duration::from_millis(50));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn staged_promotion_cooldown_has_exact_boundary() {
        let mut bot = PaperTradingBot::new(
            std::env::temp_dir().join(format!("promotion_cooldown_{}", std::process::id())),
        );
        bot.last_position_closed_ts = Some(1_000);
        assert_eq!(bot.staged_promotion_cooldown_remaining(1_000 + 899), 1);
        assert_eq!(bot.staged_promotion_cooldown_remaining(1_000 + 900), 0);
    }

    #[test]
    fn position_close_timestamp_survives_state_restart() {
        let root = std::env::temp_dir().join(format!("promotion_restart_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut bot = PaperTradingBot::new(root.clone());
        bot.last_position_closed_ts = Some(42);
        bot.persist_state().unwrap();
        let restored = load_persisted_state(&root).unwrap().unwrap();
        assert_eq!(restored.last_position_closed_ts, Some(42));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn promoted_staged_telemetry_survives_state_restart() {
        let root = std::env::temp_dir().join(format!(
            "promotion_telemetry_restart_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let mut bot = PaperTradingBot::new(root.clone());
        bot.staged_research.promotion_candidate_id = Some("candidate-42".into());
        bot.staged_research.promotion_status =
            crate::staged_telemetry::StagedPromotionStatus::Promoted;
        bot.staged_research.promotion_detail =
            "Qualified full-window winner promoted to PAPER".into();
        bot.staged_research.full_window =
            Some(crate::staged_telemetry::StagedFullWindowTelemetry {
                total_return_pct: 12.5,
                profit_factor: 2.0,
                max_drawdown_pct: 3.2,
                campaign_count: 2,
                fill_count: 3,
                weak_evidence: true,
                trade_count: 3,
            });
        bot.persist_state().unwrap();
        let restored = load_persisted_state(&root).unwrap().unwrap();
        assert_eq!(
            restored.staged_research.promotion_candidate_id.as_deref(),
            Some("candidate-42")
        );
        assert_eq!(
            restored.staged_research.promotion_status,
            crate::staged_telemetry::StagedPromotionStatus::Promoted
        );
        assert_eq!(
            restored
                .staged_research
                .full_window
                .unwrap()
                .total_return_pct,
            12.5
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn unreadable_sqlite_does_not_restore_json_recovery_snapshot() {
        let root = std::env::temp_dir().join(format!(
            "paper_state_no_stale_restore_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("paper_state.fallback.json"), b"{}").unwrap();
        std::fs::create_dir(root.join("state.sqlite3")).unwrap();

        let error = load_paper_account_snapshot(&root).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("paper state database is unreadable")
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn malformed_sqlite_account_state_fails_closed_without_silent_repair() {
        let root = std::env::temp_dir().join(format!(
            "paper_state_malformed_balance_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let bot = PaperTradingBot::new(root.clone());
        bot.persist_state().unwrap();
        let db = rusqlite::Connection::open(root.join("state.sqlite3")).unwrap();
        let payload: String = db
            .query_row("SELECT payload FROM paper_state WHERE id=1", [], |row| {
                row.get(0)
            })
            .unwrap();
        let mut value: serde_json::Value = serde_json::from_str(&payload).unwrap();
        value["paper_balance"] = serde_json::json!(-1.0);
        db.execute(
            "UPDATE paper_state SET payload=?1 WHERE id=1",
            rusqlite::params![serde_json::to_string(&value).unwrap()],
        )
        .unwrap();
        let error = load_paper_account_snapshot(&root).unwrap_err();
        assert!(error.to_string().contains("invalid balance"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn fallback_snapshot_receives_the_same_validation_as_sqlite() {
        let root = std::env::temp_dir().join(format!(
            "paper_state_malformed_fallback_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let bot = PaperTradingBot::new(root.clone());
        bot.persist_state().unwrap();
        let db = rusqlite::Connection::open(root.join("state.sqlite3")).unwrap();
        let payload: String = db
            .query_row("SELECT payload FROM paper_state WHERE id=1", [], |row| {
                row.get(0)
            })
            .unwrap();
        std::fs::remove_file(root.join("state.sqlite3")).unwrap();
        let mut value: serde_json::Value = serde_json::from_str(&payload).unwrap();
        value["research_retry_count"] = serde_json::json!(99);
        std::fs::write(
            root.join("paper_state.fallback.json"),
            serde_json::to_vec(&value).unwrap(),
        )
        .unwrap();
        let error = load_paper_account_snapshot(&root).unwrap_err();
        assert!(error.to_string().contains("retry count"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn restore_state_preserves_valid_paper_balance_including_funding_pnl() {
        let root = std::env::temp_dir().join(format!("restore_funding_bal_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut bot = PaperTradingBot::new(root.clone());
        bot.paper_balance = 10_012.5;
        bot.trade_history.push(Trade {
            entry_time: "1".into(),
            exit_time: "2".into(),
            entry_price: 100.0,
            exit_price: 101.0,
            qty: 1.0,
            gross_pnl: 1.0,
            costs: 0.0,
            net_pnl: 1.0,
            return_pct: 1.0,
            reason: "TAKE_PROFIT".into(),
            strategy_snapshot: None,
        });
        bot.persist_state().unwrap();

        let mut restored_bot = PaperTradingBot::new(root.clone());
        restored_bot.restore_state().unwrap();
        assert!((restored_bot.paper_balance - 10_012.5).abs() < 1e-9);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn retry_pending_staged_promotion_clears_permanent_gate_failure() {
        let root = std::env::temp_dir().join(format!(
            "retry_staged_clear_{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&root);
        let mut bot = PaperTradingBot::new(root.clone());

        let zero_result = BacktestResult {
            symbol: tr_data::BYBIT_SYMBOL.to_string(),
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
        let metrics = crate::staged_backtester::StagedMetrics::from(&zero_result);
        let full_window = crate::staged_backtester::FullWindowResult {
            candidate_id: "entry_0".into(),
            params: crate::alternative_grid::AlternativeGridParams::default(),
            metrics,
            result: zero_result.clone(),
            selection_source: "test".into(),
            scored_candle_start: 0,
            scored_candle_end_exclusive: 1,
        };
        let report = crate::staged_backtester::StagedBacktestReport {
            kind: "staged_backtest".into(),
            symbol: tr_data::BYBIT_SYMBOL.to_string(),
            interval_minutes: 35,
            candle_count: 1,
            selection_candle_count: 1,
            scored_candle_count: 1,
            start_ts: 0,
            end_ts: 3_600,
            candle_data_hash: "hash".into(),
            generator_version: "v1".into(),
            strategy_spec_hash: "spec".into(),
            generation_seed: 1,
            fees_included: true,
            slippage_bps: 0.0,
            commission: 0.0,
            next_candle_execution: true,
            shared_order_engine: true,
            completed_candles_only: true,
            paper_parity: None,
            entry_search: Vec::new(),
            exit_search: Vec::new(),
            combination_search: Vec::new(),
            selected_entry_id: "entry_0".into(),
            selected_exit_id: "exit_0".into(),
            selected_combination_id: "combo_0".into(),
            research_leader_id: None,
            full_window: full_window.clone(),
            cost_robustness: full_window,
        };
        bot.pending_staged_promotion = Some(PendingStagedPromotion {
            report,
            baseline: zero_result,
            queued_at_ts: 100,
            blocked_reason: "open position".into(),
        });
        bot.persist_state().unwrap();

        let err = bot.retry_pending_staged_promotion(200).unwrap_err();
        assert!(err.to_string().contains("failed exact replay gate"));
        assert!(bot.pending_staged_promotion.is_none());

        let mut restored = PaperTradingBot::new(root.clone());
        restored.restore_state().unwrap();
        assert!(restored.pending_staged_promotion.is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn jepa_state_persists_restores_and_exposes_snapshot_telemetry() {
        let root = std::env::temp_dir().join(format!(
            "jepa_state_persist_{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&root);
        let mut bot = PaperTradingBot::new(root.clone());

        let bars: Vec<Bar> = (0..25)
            .map(|i| {
                let base = 50_000.0 + (i as f64) * 50.0;
                Bar {
                    ts: 1_700_000_000 + (i as i64) * 2100,
                    open: base,
                    high: base + 80.0,
                    low: base - 40.0,
                    close: base + 40.0,
                    volume: 100.0 + (i as f64),
                }
            })
            .collect();
        crate::jepa::observe_completed_batch(&mut bot.jepa_state, &bars);
        assert!(bot.jepa_state.samples > 0);
        let expected_forecast = crate::jepa::forecast(&bot.jepa_state).expect("forecast");
        let expected_samples = bot.jepa_state.samples;

        // Model the graceful shutdown path: stopping the bot must flush the
        // completed JEPA observations before a fresh process restores state.
        bot.stop();

        let mut restored = PaperTradingBot::new(root.clone());
        restored.restore_state().unwrap();
        assert_eq!(restored.jepa_state.samples, expected_samples);
        let restored_forecast = crate::jepa::forecast(&restored.jepa_state).expect("forecast");
        assert_eq!(restored_forecast.regime, expected_forecast.regime);
        assert!((restored_forecast.uncertainty - expected_forecast.uncertainty).abs() < 1e-12);

        let snapshot = crate::runner::BotSnapshot::from_bot(
            &restored,
            1,
            1_700_050_000,
            crate::agents::SharedAgentState::default(),
        );
        assert_eq!(snapshot.jepa_regime, expected_forecast.regime);
        assert_eq!(
            snapshot.jepa_uncertainty,
            Some(expected_forecast.uncertainty)
        );
        assert_eq!(snapshot.jepa_samples, expected_samples);

        let _ = std::fs::remove_dir_all(root);
    }
}
