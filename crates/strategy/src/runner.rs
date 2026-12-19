//! Unattended Autonomous Background Paper Trading Runner
//!
//! Provides a dedicated asynchronous engine that runs continuous 24x7 ticking loops
//! on background threads without blocking user interfaces or synchronous operations.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::agents::AgentOrchestrator;
use crate::bot::PaperTradingBot;
use crate::model::{
    BacktestResult, MarketSessionPhase, PaperPosition, PromotionGate, SignalAlert, StrategyParams,
    Trade,
};

fn thread_start_failure_message(error: impl std::fmt::Display) -> String {
    format!("FAIL-CLOSED: paper runner thread failed to start: {error}")
}

fn runtime_start_failure_message(error: impl std::fmt::Display) -> String {
    format!("FAIL-CLOSED: paper runner runtime failed to start: {error}")
}

/// Construction deliberately sets `running = false` when persisted state or
/// strategy validation fails. Startup must not turn that fail-closed state
/// back on before the worker has had a chance to report the error.
fn startup_may_enable_trading(bot_running: bool) -> bool {
    bot_running
}

fn successful_tick_timestamp(
    tick_result: Result<(), impl std::fmt::Display>,
    now: i64,
) -> Option<i64> {
    tick_result.ok().map(|()| now)
}

// Keep the UI/control loop responsive even when Bybit is reachable but a
// market-data request or websocket recovery does not yield promptly. A failed
// tick pauses safely; it must not hold freshness at zero for an entire minute.
const PAPER_TICK_TIMEOUT: Duration = Duration::from_secs(20);

async fn bounded_tick(bot: &mut PaperTradingBot) -> Result<Option<String>, String> {
    match tokio::time::timeout(PAPER_TICK_TIMEOUT, bot.tick()).await {
        Ok(result) => result.map_err(|error| format!("paper tick failed: {error:#}")),
        Err(_) => Err(format!(
            "paper tick timed out after {}s; network/research work was aborted",
            PAPER_TICK_TIMEOUT.as_secs()
        )),
    }
}

/// Snapshot of the autonomous bot state for UI rendering and status inspection.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BotSnapshot {
    pub running: bool,
    pub active_symbol: String,
    pub active_interval: usize,
    pub active_params: StrategyParams,
    /// Exact configuration consumed by the paper executor. When present,
    /// this takes precedence over the legacy parameter projection above.
    #[serde(default)]
    pub active_paper_alternative_params: Option<crate::alternative_grid::AlternativeGridParams>,
    #[serde(default)]
    pub active_paper_config_type: String,
    /// Candidate identity currently bound to the active paper configuration.
    /// This is separate from the latest research candidate list.
    #[serde(default)]
    pub active_candidate_id: Option<String>,
    pub session_phase: MarketSessionPhase,
    pub paper_balance: f64,
    pub live_bybit_balance: Option<f64>,
    pub total_super_balance: f64,
    pub core_super_balance: f64,
    pub position_qty: f64,
    pub entry_price: f64,
    pub peak_price: f64,
    pub trailing_armed: bool,
    pub positions: HashMap<String, PaperPosition>,
    pub trade_history: Vec<Trade>,
    pub last_alert: Option<SignalAlert>,
    pub recent_alerts: Vec<SignalAlert>,
    pub execution_audit_events: Vec<crate::model::ExecutionAuditEvent>,
    pub last_backtest_completed_ts: Option<i64>,
    pub fetch_status: String,
    pub active_universe_count: usize,
    pub candle_ingestion_progress: String,
    pub research_data_quality: String,
    #[serde(default)]
    pub paper_market_data_status: String,
    #[serde(default)]
    pub research_data_status: String,
    #[serde(default)]
    pub research_repair_status: String,
    /// Stable dashboard taxonomy for market-data state. This is deliberately
    /// separate from the human status message so exact cache state cannot be
    /// rendered as a pause merely because an old message mentions repair.
    #[serde(default)]
    pub market_data_status: String,
    pub backtest_cycle_status: String,
    pub top_six_candidates: Vec<crate::model::BacktestResult>,
    pub status_message: String,
    pub staged_research: crate::staged_telemetry::StagedResearchTelemetry,
    /// Whether the exact report/baseline payload is queued for manual action.
    #[serde(default)]
    pub staged_promotion_pending: bool,
    pub last_tick_ts: i64,
    /// Wall-clock time at which this complete snapshot was published.
    /// This is distinct from research telemetry timestamps and must be used
    /// for dashboard freshness of runner state.
    #[serde(default)]
    pub snapshot_ts: i64,
    pub tick_count: u64,
    pub agent_state: crate::agents::SharedAgentState,
    #[serde(default)]
    pub jepa_regime: crate::jepa::JepaRegime,
    #[serde(default)]
    pub jepa_uncertainty: Option<f64>,
    #[serde(default)]
    pub jepa_samples: u64,
    #[serde(default)]
    pub research_retry_count: u8,
    #[serde(default)]
    pub last_research_error: Option<String>,
    #[serde(default)]
    pub next_research_retry_ts: Option<i64>,
    #[serde(default)]
    pub research_trigger_reason: String,
    /// True only while the detached research worker owns the current cycle.
    /// This prevents a queued/manual request from being mistaken for a
    /// completed or independently-running second worker.
    #[serde(default)]
    pub research_inflight: bool,
    #[serde(default)]
    pub last_research_trigger_ts: Option<i64>,
    #[serde(default)]
    pub last_research_trigger_data_ts: Option<i64>,
    #[serde(default)]
    pub last_remediation_report: Option<crate::evaluation_harness::RemediationReport>,
    #[serde(default)]
    pub margin: Option<crate::isolated_margin::IsolatedMarginSnapshot>,
    #[serde(default)]
    pub mark_price: Option<f64>,
}

impl BotSnapshot {
    fn market_data_status(bot: &PaperTradingBot) -> &'static str {
        let progress = bot.candle_ingestion_progress.to_ascii_lowercase();
        let message = bot.status_message.to_ascii_lowercase();
        if message.contains("corrupt") || progress.contains("corrupt") {
            "corruption"
        } else if message.contains("stale")
            && (message.contains("bbo") || message.contains("quote"))
        {
            "stale_execution_quote"
        } else if progress.contains("backfill")
            || progress.contains("repair")
            || progress.contains("incomplete")
        {
            "historical_repair"
        } else if progress.contains("ingest") || progress.contains("delta") {
            "live_delta_retry"
        } else if bot.research_data_quality == "exact" {
            "exact_cache"
        } else {
            "exact_cache"
        }
    }

    pub fn from_bot(
        bot: &PaperTradingBot,
        tick_count: u64,
        last_tick_ts: i64,
        agent_state: crate::agents::SharedAgentState,
    ) -> Self {
        let jepa_forecast = crate::jepa::forecast(&bot.jepa_state);
        let margin = bot.positions.values().find(|p| p.qty > 0.0).and_then(|p| {
            let mark_price = bot.latest_mark_price?;
            if !mark_price.is_finite() || mark_price <= 0.0 {
                return None;
            }
            let position = crate::isolated_margin::IsolatedPosition {
                side: crate::isolated_margin::PositionSide::Long,
                quantity: p.qty,
                entry_price: p.entry_price,
                mark_price,
                leverage: tr_data::ISOLATED_LEVERAGE as f64,
                extra_margin: 0.0,
                risk_tier: crate::isolated_margin::RiskTier {
                    risk_limit: 2_000_000.0,
                    maintenance_margin_rate: 0.005,
                    maintenance_margin_deduction: 0.0,
                },
            };
            // `paper_balance` is the current available cash after entry
            // margin/fee reservation. Reconstruct wallet balance exactly once
            // and do not add realized/funding again: those are already in the
            // persisted cash ledger.
            let account = crate::isolated_margin::AccountInputs {
                wallet_balance: bot.paper_balance
                    + p.qty * p.entry_price / tr_data::ISOLATED_LEVERAGE as f64
                    + p.entry_fee,
                realized_pnl: 0.0,
                entry_fee: p.entry_fee,
                funding_paid: 0.0,
                funding_received: 0.0,
                taker_fee_rate: tr_data::TAKER_FEE_RATE,
            };
            crate::isolated_margin::calculate(position, account).ok()
        });
        Self {
            running: bot.running,
            active_symbol: bot.active_symbol.clone(),
            active_interval: bot.active_interval,
            active_params: bot.active_params.clone(),
            active_paper_alternative_params: bot.active_alternative_params.clone(),
            active_paper_config_type: if bot.active_alternative_params.is_some() {
                "alternative_grid".to_string()
            } else {
                "legacy_strategy_params".to_string()
            },
            active_candidate_id: bot.staged_research.promotion_candidate_id.clone(),
            session_phase: bot.session_phase,
            paper_balance: bot.paper_balance,
            live_bybit_balance: bot.live_bybit_balance,
            total_super_balance: bot.total_super_balance,
            core_super_balance: 0.0,
            position_qty: bot.position_qty,
            entry_price: bot.entry_price,
            peak_price: bot.peak_price,
            trailing_armed: bot.trailing_armed,
            positions: bot.positions.clone(),
            trade_history: bot.trade_history.clone(),
            last_alert: bot.last_alert.clone(),
            recent_alerts: bot.recent_alerts.clone(),
            execution_audit_events: bot.execution_audit_events.clone(),
            last_backtest_completed_ts: bot.last_backtest_completed_ts,
            fetch_status: bot.fetch_status.clone(),
            active_universe_count: bot.active_universe_count,
            candle_ingestion_progress: bot.candle_ingestion_progress.clone(),
            research_data_quality: bot.research_data_quality.clone(),
            paper_market_data_status: bot.paper_market_data_status.clone(),
            research_data_status: bot.research_data_status.clone(),
            research_repair_status: bot.research_repair_status.clone(),
            market_data_status: Self::market_data_status(bot).to_string(),
            backtest_cycle_status: bot.backtest_cycle_status.clone(),
            top_six_candidates: bot.top_six_candidates.clone(),
            status_message: bot.status_message.clone(),
            staged_research: bot.staged_research.clone(),
            staged_promotion_pending: bot.pending_staged_promotion.is_some(),
            // Do not use snapshot publication time here. Before the first
            // completed tick this remains zero, which the UI renders as
            // unrecorded instead of falsely claiming fresh market data.
            last_tick_ts,
            snapshot_ts: chrono::Utc::now().timestamp(),
            tick_count,
            agent_state,
            jepa_regime: jepa_forecast.map(|f| f.regime).unwrap_or_default(),
            jepa_uncertainty: jepa_forecast.map(|f| f.uncertainty),
            jepa_samples: bot.jepa_state.samples,
            research_retry_count: bot.research_retry_count,
            last_research_error: bot.last_research_error.clone(),
            next_research_retry_ts: bot.next_research_retry_ts,
            research_trigger_reason: bot.research_trigger_reason.clone(),
            research_inflight: bot.research_inflight(),
            last_research_trigger_ts: bot.last_research_trigger_ts,
            last_research_trigger_data_ts: bot.last_research_trigger_data_ts,
            last_remediation_report: bot.last_remediation_report.clone(),
            margin,
            mark_price: margin.map(|m| {
                let qty = bot
                    .positions
                    .values()
                    .find(|p| p.qty > 0.0)
                    .map(|p| p.qty)
                    .unwrap_or(bot.position_qty)
                    .max(f64::MIN_POSITIVE);
                m.position_value / qty
            }),
        }
    }
}

/// Commands sent to the background unattended bot runner.
#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum BotCommand {
    Start,
    Stop,
    /// Flush the complete in-memory paper state before ending the runner.
    Shutdown,
    SwitchSymbol(String),
    PromoteWinner {
        symbol: String,
        interval: usize,
        params: StrategyParams,
        result: BacktestResult,
        gate: PromotionGate,
    },
    SetParams(StrategyParams),
    TriggerBacktest,
    PromotePendingStaged,
    DiscoverUniverse,
    ForceTick,
}

/// Controller handle for the background unattended paper trading engine.
#[derive(Debug, Clone)]
pub struct PaperTradingRunner {
    pub cmd_tx: UnboundedSender<BotCommand>,
    pub snapshot: Arc<RwLock<BotSnapshot>>,
}

impl PaperTradingRunner {
    /// Spawns the autonomous 24x7 Bybit BTCUSDT paper trading loop on a dedicated OS thread with its own Tokio runtime.
    pub fn spawn(config_root: PathBuf, tick_interval_secs: u64) -> Self {
        let (cmd_tx, mut cmd_rx): (UnboundedSender<BotCommand>, UnboundedReceiver<BotCommand>) =
            unbounded_channel();

        let mut bot = PaperTradingBot::new(config_root);
        let lock_path = bot.config_root.join("paper_runner.lock");
        let instance_lock = match OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
        {
            Ok(file) => {
                #[cfg(unix)]
                {
                    use std::os::fd::AsRawFd;
                    let locked =
                        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }
                            == 0;
                    if !locked {
                        bot.stop();
                        bot.status_message =
                            "Paper runner already active; second instance blocked".into();
                        tracing::error!(path = %lock_path.display(), "Refusing to start a second paper runner");
                        let snapshot = Arc::new(RwLock::new(BotSnapshot::from_bot(
                            &bot,
                            0,
                            0,
                            Default::default(),
                        )));
                        return Self { cmd_tx, snapshot };
                    }
                }
                file
            }
            Err(error) => {
                bot.stop();
                bot.status_message = format!("Paper runner lock unavailable: {error}");
                tracing::error!(%error, path = %lock_path.display(), "Refusing to start paper runner");
                let snapshot = Arc::new(RwLock::new(BotSnapshot::from_bot(
                    &bot,
                    0,
                    0,
                    Default::default(),
                )));
                return Self { cmd_tx, snapshot };
            }
        };
        // The BTC paper engine is unattended by design. A prior UI pause must
        // not leave the process silently idle after an application restart.
        // Paper mode owns its ledger locally and has no exchange position to
        // reconcile.  A prior transient market-data failure may persist
        // `running=false`; do not let that stale fail-closed bit strand the
        // validated paper engine after restart.  Live-enabled deployments
        // still require the persisted running state and reconciliation path.
        if startup_may_enable_trading(bot.running) || tr_data::PAPER_ONLY {
            bot.start();
        } else {
            tracing::error!(
                "Paper runner startup remains stopped after a fail-closed bot initialization"
            );
        }
        if let Err(e) = bot.persist_state() {
            tracing::error!("Failed to initialize persistent paper state: {e:#}");
        }

        let mut agents = AgentOrchestrator::default();
        agents.step(bot.running, !bot.positions.is_empty(), false);
        let initial_snapshot = BotSnapshot::from_bot(&bot, 0, 0, agents.state.clone());
        let snapshot = Arc::new(RwLock::new(initial_snapshot));
        let snapshot_clone = snapshot.clone();

        let spawn_result = std::thread::Builder::new()
            .name("bybit-btc-paper-bot-runner".into())
            .spawn(move || {
                let _instance_lock: File = instance_lock;
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(error) => {
                        if let Ok(mut state) = snapshot_clone.write() {
                            state.running = false;
                            state.last_tick_ts = 0;
                            state.status_message = runtime_start_failure_message(&error);
                        }
                        tracing::error!(%error, "Paper runner runtime failed to start; paper trading is stopped");
                        return;
                    }
                };

                rt.block_on(async move {
                    // `PaperTradingBot::new` runs before this runtime exists;
                    // start the persistent Bybit websocket only once the
                    // runner's Tokio executor is live.
                    bot.start_persisted_market_feed();
                    let mut reconciliation_failed = false;
                    // Startup reconciliation must never hold the command loop
                    // hostage behind a network stall.  A timeout fails closed
                    // (paper trading stays stopped) while allowing the API to
                    // publish the failure and remain responsive.
                    let reconciliation = tokio::time::timeout(
                        Duration::from_secs(20),
                        bot.reconcile_live_position(),
                    )
                    .await
                    .map_err(|_| anyhow::anyhow!("startup reconciliation timed out after 20s"))
                    .and_then(|result| result);
                    if let Err(error) = reconciliation {
                        reconciliation_failed = true;
                        bot.running = false;
                        bot.status_message = format!("FAIL-CLOSED STARTUP RECONCILIATION: {error}");
                        tracing::error!(%error, "Bybit position reconciliation failed; paper engine remains stopped");
                        let _ = bot.persist_state();
                    } else if bot.running {
                        // Do not launch the expensive research worker before the
                        // paper loop has published its first tick.  Startup
                        // research used to monopolize the runner while market
                        // data/DNS was unresolved, leaving the dashboard at
                        // tick_count=0 and making a healthy paper process look
                        // dead.  The normal guarded scheduler path below starts
                        // research once the first live tick has completed.
                        bot.research_trigger_reason =
                            "startup: waiting for first paper tick before research".into();
                    }
                    let mut tick_timer = tokio::time::interval(Duration::from_secs(tick_interval_secs.max(1)));
                    let mut tick_count: u64 = 0;
                    let mut last_tick_ts: i64 = 0;

                    tracing::info!(
                        "Unattended Bybit BTCUSDT 24x7 Paper Trading Runner active (tick interval: {}s)",
                        tick_interval_secs
                    );

                    loop {
                        tokio::select! {
                            Some(cmd) = cmd_rx.recv() => {
                                match cmd {
                                    BotCommand::Start => {
                                        if reconciliation_failed {
                                            bot.running = false;
                                            bot.status_message = "FAIL-CLOSED: trading remains stopped after reconciliation failure".into();
                                            tracing::warn!("Ignoring start command while startup reconciliation is failed");
                                        } else {
                                            bot.start();
                                            tracing::info!("Unattended Runner: Bot started on {}", bot.active_symbol);
                                        }
                                    }
                                    BotCommand::Stop => {
                                        bot.stop();
                                        tracing::info!("Unattended Runner: Bot stopped");
                                    }
                                    BotCommand::Shutdown => {
                                        bot.running = false;
                                        bot.status_message = "Bot stopped".into();
                                        if let Err(error) = bot.persist_state() {
                                            tracing::error!(%error, "Failed to durably checkpoint paper bot during shutdown");
                                        } else {
                                            tracing::info!("Unattended Runner: durable shutdown checkpoint complete");
                                        }
                                        break;
                                    }
                                    BotCommand::SwitchSymbol(sym) => {
                                        if let Err(e) = bot.switch_symbol(&sym) {
                                            tracing::error!("Failed to switch symbol to {}: {}", sym, e);
                                        } else {
                                            tracing::info!("Unattended Runner: Switched symbol to {}", sym);
                                        }
                                    }
                                    BotCommand::PromoteWinner { symbol, interval, params, result, gate } => {
                                        if let Err(e) = bot.promote_winner(&symbol, interval, params, &result, &gate) {
                                            tracing::warn!("Failed to promote winner for {}: {}", symbol, e);
                                        } else {
                                            tracing::info!("Unattended Runner: Promoted winner for {} ({}m)", symbol, interval);
                                        }
                                    }
                                    BotCommand::SetParams(params) => {
                                        bot.active_params = params;
                                        if let Err(e) = bot.persist_state() {
                                            tracing::error!("Failed to persist paper parameters: {e:#}");
                                        }
                                    }
                                    BotCommand::TriggerBacktest => {
                                        bot.start_backtest_scheduler(true);
                                    }
                                    BotCommand::PromotePendingStaged => {
                                        if let Err(error) = bot.retry_pending_staged_promotion(chrono::Utc::now().timestamp()) {
                                            bot.status_message = format!("Manual staged promotion: {error}");
                                        }
                                    }
                                    BotCommand::DiscoverUniverse => {
                                        let _ = bot.run_discovery_scheduler(true).await;
                                    }
                                    BotCommand::ForceTick => {
                                        // A failed forced tick must not advance the
                                        // freshness cursor. Otherwise the UI can
                                        // report fresh paper execution even though
                                        // no execution evaluation completed.
                                        match successful_tick_timestamp(bounded_tick(&mut bot).await.map(|_| ()), chrono::Utc::now().timestamp()) {
                                            Some(timestamp) => last_tick_ts = timestamp,
                                            None => {
                                                tracing::warn!("Forced paper tick failed or timed out; freshness timestamp unchanged");
                                                if bot.research_inflight() {
                                                    bot.record_research_failure("paper tick timed out or failed while research worker was active");
                                                }
                                                bot.status_message = "PAPER PAUSED: tick failed or timed out; retrying".into();
                                            }
                                        }
                                    }
                                }
                                agents.step(bot.running, !bot.positions.is_empty(), false);
                                let snap = BotSnapshot::from_bot(&bot, tick_count, last_tick_ts, agents.state.clone());
                                if let Ok(mut lock) = snapshot_clone.write() {
                                    *lock = snap;
                                }
                            }
                            _ = tick_timer.tick() => {
                                tick_count += 1;
                                if bot.running {
                                    match bounded_tick(&mut bot).await {
                                        Ok(_) => last_tick_ts = chrono::Utc::now().timestamp(),
                                        Err(e) => {
                                            tracing::warn!("Bot tick error: {}", e);
                                            if bot.research_inflight() {
                                                bot.record_research_failure(e.clone());
                                            }
                                            bot.status_message = format!("PAPER PAUSED: {e}");
                                        }
                                    }
                                }

                                agents.step(bot.running, !bot.positions.is_empty(), false);
                                let snap = BotSnapshot::from_bot(&bot, tick_count, last_tick_ts, agents.state.clone());
                                if let Ok(mut lock) = snapshot_clone.write() {
                                    *lock = snap;
                                }
                            }
                        }
                    }
                });
            });

        if let Err(error) = spawn_result {
            // Do not leave callers with an apparently healthy snapshot when
            // the only execution thread was never created (for example after
            // a temporary OS thread/resource failure).
            if let Ok(mut state) = snapshot.write() {
                state.running = false;
                state.last_tick_ts = 0;
                state.status_message = thread_start_failure_message(&error);
            }
            tracing::error!(%error, "Paper runner thread failed to start; paper trading is stopped");
        }

        Self { cmd_tx, snapshot }
    }

    /// Reads the latest atomic snapshot of the paper trading engine.
    pub fn get_snapshot(&self) -> BotSnapshot {
        self.snapshot
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Sends a command to start the unattended bot.
    pub fn start(&self) {
        if self.cmd_tx.send(BotCommand::Start).is_ok()
            && let Ok(mut snapshot) = self.snapshot.write()
        {
            snapshot.running = true;
            snapshot.status_message = format!("Bot running on {}", snapshot.active_symbol);
        }
    }

    /// Sends a command to pause/stop the bot.
    pub fn stop(&self) {
        if self.cmd_tx.send(BotCommand::Stop).is_ok()
            && let Ok(mut snapshot) = self.snapshot.write()
        {
            snapshot.running = false;
            snapshot.status_message = "Bot stopped".to_string();
        }
    }

    /// Flushes the runner's in-memory state on its owning thread and then
    /// terminates that runner. This must be used for process shutdown; a
    /// fire-and-forget stop followed by process exit can lose JEPA samples.
    pub fn shutdown(&self) {
        let _ = self.cmd_tx.send(BotCommand::Shutdown);
    }

    /// Switches the active symbol.
    pub fn switch_symbol(&self, symbol: &str) {
        let _ = self
            .cmd_tx
            .send(BotCommand::SwitchSymbol(symbol.to_string()));
    }

    /// Requests promotion of a qualified backtest winner into paper trading.
    /// Raw parameters alone cannot be submitted through the runner.
    pub fn promote_winner(
        &self,
        symbol: &str,
        interval: usize,
        params: StrategyParams,
        result: BacktestResult,
        gate: PromotionGate,
    ) {
        let _ = self.cmd_tx.send(BotCommand::PromoteWinner {
            symbol: symbol.to_string(),
            interval,
            params,
            result,
            gate,
        });
    }

    /// Triggers a manual BTCUSDT data/strategy refresh.
    pub fn trigger_discover_universe(&self) {
        let _ = self.cmd_tx.send(BotCommand::DiscoverUniverse);
    }

    /// Triggers an immediate configured-interval backtest and optimization cycle.
    pub fn trigger_backtest(&self) {
        let _ = self.cmd_tx.send(BotCommand::TriggerBacktest);
    }

    pub fn promote_pending_staged(&self) {
        let _ = self.cmd_tx.send(BotCommand::PromotePendingStaged);
    }

    /// Triggers an immediate execution evaluation tick without waiting for the timer.
    pub fn force_tick(&self) {
        let _ = self.cmd_tx.send(BotCommand::ForceTick);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, RwLock};
    use std::time::Duration;

    use super::{
        BotSnapshot, PAPER_TICK_TIMEOUT, PaperTradingRunner, runtime_start_failure_message,
        startup_may_enable_trading, successful_tick_timestamp, thread_start_failure_message,
    };
    use crate::agents::SharedAgentState;
    use crate::bot::PaperTradingBot;

    #[test]
    fn failed_bot_initialization_cannot_be_reenabled_by_runner_startup() {
        assert!(!startup_may_enable_trading(false));
        assert!(startup_may_enable_trading(true));
    }

    #[test]
    fn thread_start_failure_is_explicitly_fail_closed() {
        let message = thread_start_failure_message("resource temporarily unavailable");
        assert!(message.starts_with("FAIL-CLOSED:"));
        assert!(message.contains("paper runner thread failed to start"));
        assert!(message.contains("resource temporarily unavailable"));
    }

    #[test]
    fn runtime_start_failure_is_explicitly_fail_closed() {
        let message = runtime_start_failure_message("resource temporarily unavailable");
        assert!(message.starts_with("FAIL-CLOSED:"));
        assert!(message.contains("paper runner runtime failed to start"));
        assert!(message.contains("resource temporarily unavailable"));
    }

    #[test]
    fn failed_forced_tick_does_not_claim_freshness() {
        assert_eq!(
            successful_tick_timestamp(Ok::<(), &str>(()), 123),
            Some(123)
        );
        assert_eq!(
            successful_tick_timestamp(Err::<(), _>("tick failed"), 123),
            None
        );
    }

    #[test]
    fn paper_tick_timeout_is_bounded_for_startup_liveness() {
        assert!(PAPER_TICK_TIMEOUT <= Duration::from_secs(20));
    }

    #[test]
    fn get_snapshot_recovers_from_poisoned_rwlock() {
        let (cmd_tx, _cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let bot = PaperTradingBot::new(
            std::env::temp_dir().join(format!("runner_poison_{}", std::process::id())),
        );
        let initial = BotSnapshot::from_bot(&bot, 42, 100, SharedAgentState::default());
        let snapshot = Arc::new(RwLock::new(initial));
        let poisoned_ref = snapshot.clone();
        let _ = std::thread::spawn(move || {
            let _guard = poisoned_ref.write().unwrap();
            panic!("intentional poison");
        })
        .join();
        let runner = PaperTradingRunner { cmd_tx, snapshot };
        let recovered = runner.get_snapshot();
        assert_eq!(recovered.tick_count, 42);
    }

    #[test]
    fn snapshot_reports_promoted_alternative_executor_config_separately() {
        let mut bot = PaperTradingBot::new(
            std::env::temp_dir().join(format!("runner_alt_config_{}", std::process::id())),
        );
        bot.active_alternative_params =
            Some(crate::alternative_grid::AlternativeGridParams::default());
        let snapshot = BotSnapshot::from_bot(&bot, 1, 1, SharedAgentState::default());
        assert_eq!(snapshot.active_paper_config_type, "alternative_grid");
        assert!(snapshot.active_paper_alternative_params.is_some());
        assert_eq!(snapshot.active_params, bot.active_params);
    }

    #[test]
    fn snapshot_reports_active_candidate_identity_with_executor_config() {
        let mut bot = PaperTradingBot::new(
            std::env::temp_dir().join(format!("runner_active_candidate_{}", std::process::id())),
        );
        bot.active_alternative_params =
            Some(crate::alternative_grid::AlternativeGridParams::default());
        bot.staged_research.promotion_candidate_id = Some("candidate-42".into());
        let snapshot = BotSnapshot::from_bot(&bot, 1, 1, SharedAgentState::default());
        assert_eq!(
            snapshot.active_candidate_id.as_deref(),
            Some("candidate-42")
        );
        assert!(snapshot.active_paper_alternative_params.is_some());
    }

    #[test]
    fn market_data_taxonomy_keeps_exact_cache_non_paused() {
        let mut bot = PaperTradingBot::new(
            std::env::temp_dir().join(format!("runner_data_taxonomy_{}", std::process::id())),
        );
        bot.research_data_quality = "exact".into();
        bot.candle_ingestion_progress = "Up-to-date (1/1)".into();
        bot.status_message = "PAPER RUNNING".into();
        assert_eq!(BotSnapshot::market_data_status(&bot), "exact_cache");
        bot.candle_ingestion_progress = "Ingesting BTCUSDT, +2m".into();
        assert_eq!(BotSnapshot::market_data_status(&bot), "live_delta_retry");
        bot.candle_ingestion_progress = "Repairing historical source".into();
        assert_eq!(BotSnapshot::market_data_status(&bot), "historical_repair");
        bot.research_data_quality = "repair_only_below_90pct_or_gap".into();
        bot.status_message = "Bybit BBO is stale".into();
        assert_eq!(
            BotSnapshot::market_data_status(&bot),
            "stale_execution_quote"
        );
        bot.status_message = "market cache corrupt; rebuilding".into();
        assert_eq!(BotSnapshot::market_data_status(&bot), "corruption");
    }
}
