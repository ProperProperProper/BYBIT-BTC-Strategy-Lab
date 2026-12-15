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

/// Snapshot of the autonomous bot state for UI rendering and status inspection.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BotSnapshot {
    pub running: bool,
    pub active_symbol: String,
    pub active_interval: usize,
    pub active_params: StrategyParams,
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
    pub last_backtest_completed_ts: Option<i64>,
    pub fetch_status: String,
    pub active_universe_count: usize,
    pub candle_ingestion_progress: String,
    pub backtest_cycle_status: String,
    pub top_six_candidates: Vec<crate::model::BacktestResult>,
    pub status_message: String,
    pub staged_research: crate::staged_telemetry::StagedResearchTelemetry,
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
}

impl BotSnapshot {
    pub fn from_bot(
        bot: &PaperTradingBot,
        tick_count: u64,
        last_tick_ts: i64,
        agent_state: crate::agents::SharedAgentState,
    ) -> Self {
        let jepa_forecast = crate::jepa::forecast(&bot.jepa_state);
        Self {
            running: bot.running,
            active_symbol: bot.active_symbol.clone(),
            active_interval: bot.active_interval,
            active_params: bot.active_params.clone(),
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
            last_backtest_completed_ts: bot.last_backtest_completed_ts,
            fetch_status: bot.fetch_status.clone(),
            active_universe_count: bot.active_universe_count,
            candle_ingestion_progress: bot.candle_ingestion_progress.clone(),
            backtest_cycle_status: bot.backtest_cycle_status.clone(),
            top_six_candidates: bot.top_six_candidates.clone(),
            status_message: bot.status_message.clone(),
            staged_research: bot.staged_research.clone(),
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
        }
    }
}

/// Commands sent to the background unattended bot runner.
#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum BotCommand {
    Start,
    Stop,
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
        if startup_may_enable_trading(bot.running) {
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
                    if let Err(error) = bot.reconcile_live_position().await {
                        reconciliation_failed = true;
                        bot.running = false;
                        bot.status_message = format!("FAIL-CLOSED STARTUP RECONCILIATION: {error}");
                        tracing::error!(%error, "Bybit position reconciliation failed; paper engine remains stopped");
                        let _ = bot.persist_state();
                    } else if bot.running {
                        // Always begin a fresh research attempt on app startup once
                        // reconciliation succeeds. The persisted last-completed
                        // timestamp controls the 15-minute cadence after this
                        // attempt; it must not suppress the first run after a restart.
                        bot.start_backtest_scheduler(true);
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
                                    BotCommand::DiscoverUniverse => {
                                        let _ = bot.run_discovery_scheduler(true).await;
                                    }
                                    BotCommand::ForceTick => {
                                        // A failed forced tick must not advance the
                                        // freshness cursor. Otherwise the UI can
                                        // report fresh paper execution even though
                                        // no execution evaluation completed.
                                        match successful_tick_timestamp(bot.tick().await.map(|_| ()), chrono::Utc::now().timestamp()) {
                                            Some(timestamp) => last_tick_ts = timestamp,
                                            None => tracing::warn!("Forced paper tick failed; freshness timestamp unchanged"),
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
                                    match bot.tick().await {
                                        Ok(_) => last_tick_ts = chrono::Utc::now().timestamp(),
                                        Err(e) => tracing::warn!("Bot tick error: {}", e),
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
        let _ = self.cmd_tx.send(BotCommand::Start);
    }

    /// Sends a command to pause/stop the bot.
    pub fn stop(&self) {
        let _ = self.cmd_tx.send(BotCommand::Stop);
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

    /// Triggers an immediate execution evaluation tick without waiting for the timer.
    pub fn force_tick(&self) {
        let _ = self.cmd_tx.send(BotCommand::ForceTick);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, RwLock};

    use super::{
        BotSnapshot, PaperTradingRunner, runtime_start_failure_message,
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
}
