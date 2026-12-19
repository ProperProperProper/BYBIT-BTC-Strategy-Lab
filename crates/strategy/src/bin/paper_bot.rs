use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tr_strategy::PaperTradingRunner;

const STRATEGY_UPDATE_INTERVAL_SECS: u64 = 86_400;

struct Config {
    config_root: PathBuf,
    tick_secs: u64,
    port: u16,
    once: bool,
}

fn parse_args() -> Result<Option<Config>, String> {
    let mut config_root = tr_data::runtime_dir();
    let mut tick_secs = 60_u64;
    let mut port = 8787_u16;
    let mut once = false;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                println!(
                    "usage: paper_bot [--config-root PATH] [--tick-secs N] [--port PORT] [--once]\n\
                     \n\
                     Options:\n\
                     \x20 --config-root PATH  Runtime/state directory (default: {})\n\
                     \x20 --tick-secs N       Tick interval in seconds (default: 60)\n\
                     \x20 --port PORT         Local web GUI port (default: 8787)\n\
                     \x20 --once              Run one forced tick, print snapshot, and exit",
                    config_root.display()
                );
                return Ok(None);
            }
            "--config-root" => {
                let value = args
                    .next()
                    .ok_or_else(|| "--config-root requires a path".to_string())?;
                config_root = PathBuf::from(value);
            }
            "--tick-secs" => {
                let value = args
                    .next()
                    .ok_or_else(|| "--tick-secs requires an integer".to_string())?;
                tick_secs = value
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --tick-secs value: {value}"))?
                    .max(1);
            }
            "--port" => {
                let value = args
                    .next()
                    .ok_or_else(|| "--port requires a port number".to_string())?;
                port = value
                    .parse::<u16>()
                    .map_err(|_| format!("invalid --port value: {value}"))?;
            }
            "--once" => {
                once = true;
            }
            other => {
                return Err(format!("unknown argument: {other}"));
            }
        }
    }

    Ok(Some(Config {
        config_root,
        tick_secs,
        port,
        once,
    }))
}

fn print_snapshot(snap: &tr_strategy::BotSnapshot) {
    let jepa_uncertainty = snap
        .jepa_uncertainty
        .map(|u| format!("{u:.4}"))
        .unwrap_or_else(|| "n/a".into());
    println!(
        "[tick={}] running={} symbol={} balance={:.2} pos_qty={:.4} jepa={:?}(samples={}, unc={}) status={}",
        snap.tick_count,
        snap.running,
        snap.active_symbol,
        snap.paper_balance,
        snap.position_qty,
        snap.jepa_regime,
        snap.jepa_samples,
        jepa_uncertainty,
        snap.status_message
    );
}

const DASHBOARD_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>BYBIT-BTC-Strategy-Lab · Paper Bot</title>
<style>
  :root { --bg:#0b0f17; --card:#131a26; --border:#232f42; --text:#e6edf7; --muted:#8b9bb4; --green:#22c55e; --red:#ef4444; --amber:#f59e0b; --blue:#3b82f6; }
  * { box-sizing: border-box; font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, monospace; }
  body { margin:0; padding:20px; background:var(--bg); color:var(--text); }
  .wrap { max-width:980px; margin:0 auto; }
  .header { display:flex; justify-content:space-between; align-items:center; margin-bottom:16px; }
  .badge { padding:4px 10px; border-radius:999px; font-size:12px; font-weight:600; background:#1e293b; }
  .badge.ok { background:rgba(34,197,94,.15); color:var(--green); }
  .badge.warn { background:rgba(245,158,11,.15); color:var(--amber); }
  .grid { display:grid; grid-template-columns:repeat(auto-fit,minmax(200px,1fr)); gap:12px; margin-bottom:16px; }
  .card { background:var(--card); border:1px solid var(--border); border-radius:10px; padding:14px; }
  .label { font-size:11px; text-transform:uppercase; color:var(--muted); margin-bottom:6px; }
  .val { font-size:22px; font-weight:700; }
  .sub { font-size:12px; color:var(--muted); margin-top:4px; }
  .pos { color:var(--green); } .neg { color:var(--red); }
  table { width:100%; border-collapse:collapse; font-size:12px; }
  th, td { text-align:left; padding:8px 6px; border-bottom:1px solid var(--border); }
  th { color:var(--muted); font-weight:600; }
</style>
</head>
<body>
<div class="wrap">
  <div class="header">
    <div>
      <h2 style="margin:0">BYBIT-BTC-Strategy-Lab</h2>
      <div class="sub" id="status">Connecting...</div>
    </div>
    <div style="display:flex; gap:8px; align-items:center">
      <button id="toggle-btn" onclick="toggleBot()" style="padding:6px 12px;border-radius:6px;border:1px solid var(--border);background:#1e293b;color:var(--text);cursor:pointer;font-weight:600">...</button>
      <button id="research-btn" onclick="runResearchNow()" style="padding:6px 12px;border-radius:6px;border:1px solid #2563eb;background:#1d4ed8;color:white;cursor:pointer;font-weight:600">Run research now</button>
      <span class="badge" id="run-badge">...</span>
    </div>
  </div>

  <div style="display:flex;justify-content:space-between;align-items:center;margin-bottom:8px">
    <div class="label" style="margin:0">15m Adaptive Paper Trader</div>
    <span class="badge" id="t15-badge">...</span>
  </div>
  <div class="grid">
    <div class="card">
      <div class="label">Account Equity (entry-marked)</div>
      <div class="val" id="balance">$--</div>
      <div class="sub" id="tick-info">tick --</div>
    </div>
    <div class="card">
      <div class="label">Realized PnL</div>
      <div class="val" id="pnl">$--</div>
      <div class="sub" id="trades-info">-- trades</div>
    </div>
    <div class="card">
      <div class="label">Open Paper Position</div>
      <div class="val" id="pos-qty">Flat</div>
      <div class="sub" id="pos-detail">No open position</div>
    </div>
    <div class="card">
      <div class="label">JEPA Telemetry</div>
      <div class="val" id="jepa-regime">--</div>
      <div class="sub" id="jepa-sub">samples --</div>
    </div>
    <div class="card">
      <div class="label">Research Harness</div>
      <div class="val" id="research-state">--</div>
      <div class="sub" id="research-stage">stage --</div>
      <div class="sub" id="research-trigger">trigger --</div>
      <div id="research-stages" class="sub" style="margin-top:8px;line-height:1.6">all stages --</div>
    </div>
  </div>

  <div class="card" style="margin-bottom:16px">
    <div class="label">Repair visibility</div>
    <div class="sub" id="paper-repair-impact">Paper impact: --</div>
    <div class="sub" id="research-repair-detail">Research repair: --</div>
    <div class="sub" id="research-repair-progress">Progress: --</div>
  </div>

  <div class="card" style="margin-bottom:16px">
    <div class="label">Active Strategy In Use (paper.json)</div>
    <div id="active-strat" class="sub" style="color:var(--text)">Loading...</div>
  </div>

  <div class="card" style="margin-bottom:16px">
    <div class="label">Authoritative Staged Promotion</div>
    <button id="promote-staged-btn" onclick="promoteStaged()" style="margin:8px 0;padding:6px 12px;border-radius:6px;border:1px solid #16a34a;background:#166534;color:white;cursor:pointer;font-weight:600">Promote qualified staged winner</button>
    <div id="promotion-summary" class="sub" style="color:var(--text)">No promotion telemetry yet</div>
  </div>

  <div class="card" style="margin-bottom:16px">
    <div class="label">Recent Paper Trades (15m Adaptive)</div>
    <table>
      <thead><tr><th>Entry</th><th>Exit</th><th>Qty</th><th>Entry $</th><th>Exit $</th><th>Net PnL</th><th>Reason</th></tr></thead>
      <tbody id="trades-body"><tr><td colspan="7" style="color:var(--muted)">No trades yet</td></tr></tbody>
    </table>
  </div>

  <div style="display:flex;justify-content:space-between;align-items:center;margin-bottom:8px">
    <div class="label" style="margin:0">24h Daily Paper Trader</div>
    <span class="badge" id="t24-badge">...</span>
  </div>
  <div class="grid">
    <div class="card">
      <div class="label">Wallet Balance (Bybit isolated)</div>
      <div class="val" id="t24-balance">$--</div>
      <div class="sub" id="t24-tick-info">available cash · tick --</div>
    </div>
    <div class="card">
      <div class="label">Realized PnL</div>
      <div class="val" id="t24-pnl">$--</div>
      <div class="sub" id="t24-trades-info">-- trades</div>
    </div>
    <div class="card">
      <div class="label">Open Paper Position</div>
      <div class="val" id="t24-pos">Flat</div>
      <div class="sub" id="t24-pos-detail">No open position</div>
    </div>
    <div class="card">
      <div class="label">Next 24h Update</div>
      <div class="val" id="t24-next">--</div>
      <div class="sub" id="t24-status">...</div>
    </div>
  </div>

  <div class="card" style="margin-bottom:16px">
    <div class="label">Active Strategy In Use (24h paper.json)</div>
    <div style="display:flex;gap:10px;align-items:center;margin:8px 0">
      <button onclick="applyLatest24h()" style="padding:7px 12px;border-radius:6px;border:1px solid var(--border);background:#14532d;color:var(--text);cursor:pointer;font-weight:600">Apply latest strategy</button>
      <span id="t24-apply-status" class="sub"></span>
    </div>
    <div id="t24-strat" class="sub" style="color:var(--text)">Loading...</div>
  </div>

  <div class="card" style="margin-bottom:16px">
    <div class="label">Recent Paper Trades (24h Daily)</div>
    <table>
      <thead><tr><th>Entry</th><th>Exit</th><th>Qty</th><th>Entry $</th><th>Exit $</th><th>Net PnL</th><th>Reason</th></tr></thead>
      <tbody id="t24-trades-body"><tr><td colspan="7" style="color:var(--muted)">No trades yet</td></tr></tbody>
    </table>
  </div>

  <div class="card" style="margin-bottom:16px">
    <div class="label">Top Research Candidates (Latest Staged Report)</div>
    <table>
      <thead><tr><th>#</th><th>Class</th><th>Return</th><th>Max DD</th><th>Cum Loss</th><th>PF</th><th>Win Rate</th><th>Campaigns</th><th>Trades</th><th>Entries</th><th>Exits</th></tr></thead>
      <tbody id="candidates-body"><tr><td colspan="8" style="color:var(--muted)">Loading...</td></tr></tbody>
    </table>
  </div>
</div>
<script>
let isRunning = false;
async function toggleBot() {
  await fetch(isRunning ? '/api/stop' : '/api/start', { method: 'POST' });
  setTimeout(refresh, 250);
}
async function runResearchNow() {
  const button = document.getElementById('research-btn');
  button.disabled = true;
  button.textContent = 'Research queued...';
  try {
    const response = await fetch('/api/run-research-now', { method: 'POST' });
    const result = await response.json();
    button.textContent = result.message || (result.ok ? 'Research queued' : 'Research unavailable');
  } catch (_) {
    button.textContent = 'Research request failed';
  }
  setTimeout(() => { button.disabled = false; button.textContent = 'Run research now'; refresh(); }, 1500);
}
async function promoteStaged() {
  const button = document.getElementById('promote-staged-btn');
  button.disabled = true;
  const response = await fetch('/api/promote-staged', { method: 'POST' });
  const result = await response.json().catch(() => ({}));
  button.textContent = result.message || 'Manual promotion requested';
  setTimeout(() => { button.disabled = false; button.textContent = 'Promote qualified staged winner'; refresh(); }, 1800);
}
async function applyLatest24h() {
  const status = document.getElementById('t24-apply-status');
  status.textContent = 'Applying...';
  const response = await fetch('/api/apply-latest-24h', { method: 'POST' });
  const result = await response.json();
  status.textContent = result.message || (result.ok ? 'Applied' : 'Not applied');
  setTimeout(refresh, 250);
}
function renderTrades(tbodyId, trades) {
  const tbody = document.getElementById(tbodyId);
  if (trades.length > 0) {
    tbody.innerHTML = trades.slice(-10).reverse().map(t => {
      const cls = t.net_pnl >= 0 ? 'pos' : 'neg';
      return `<tr><td>${t.entry_time}</td><td>${t.exit_time}</td><td>${t.qty.toFixed(4)}</td><td>$${t.entry_price.toFixed(2)}</td><td>$${t.exit_price.toFixed(2)}</td><td class="${cls}">${t.net_pnl >= 0 ? '+' : ''}$${t.net_pnl.toFixed(2)}</td><td>${t.reason}</td></tr>`;
    }).join('');
  } else {
    tbody.innerHTML = '<tr><td colspan="7" style="color:var(--muted)">No trades yet</td></tr>';
  }
}
async function refresh() {
  try {
    const r = await fetch('/api/status');
    const s = await r.json();
    isRunning = !!s.running;
    const btn = document.getElementById('toggle-btn');
    btn.textContent = isRunning ? 'Stop Bot' : 'Start Bot';
    const badge = document.getElementById('run-badge');
    badge.textContent = s.running ? 'RUNNING' : 'STOPPED';
    badge.className = 'badge ' + (s.running ? 'ok' : 'warn');
    const t15Badge = document.getElementById('t15-badge');
    t15Badge.textContent = s.running ? 'RUNNING' : 'STOPPED';
    t15Badge.className = 'badge ' + (s.running ? 'ok' : 'warn');
    const ingestion = s.research_repair_status || s.candle_ingestion_progress || '';
    const quality = s.research_data_status || s.research_data_quality || 'unknown';
    const qualityLabel = quality === 'exact' ? 'EXACT DATA' : quality === 'degraded_incomplete_90pct_plus' ? 'DEGRADED DATA · PROMOTION BLOCKED' : quality === 'repair_only_below_90pct_or_gap' ? 'REPAIR ONLY' : quality.toUpperCase();
    const dataState = s.paper_market_data_status || s.market_data_status || 'unknown';
    const dataLabel = {
      live_paper_cache: 'LIVE PAPER CACHE',
      exact_paper_cache_delta_retry: 'PAPER CACHE · DELTA RETRY',
      paper_cache_stale: 'PAPER CACHE STALE',
      paper_cache_unavailable: 'PAPER CACHE UNAVAILABLE',
      exact_cache: 'EXACT PAPER CACHE',
      live_delta_retry: 'LIVE DELTA RETRY',
      historical_repair: 'HISTORICAL REPAIR',
      stale_execution_quote: 'STALE EXECUTION QUOTE',
      corruption: 'CORRUPTION'
    }[dataState] || dataState.toUpperCase();
    const blockingDataState = dataState === 'paper_cache_stale' || dataState === 'paper_cache_unavailable' || dataState === 'stale_execution_quote' || dataState === 'corruption';
    const liveStatus = blockingDataState
      ? `PAPER PAUSED · ${s.status_message || dataLabel}`
      : (dataState === 'live_paper_cache' || dataState === 'exact_cache' ? s.status_message : `${dataLabel} · ${s.status_message || ingestion}`);
    document.getElementById('status').textContent = `${s.active_symbol} (${s.active_interval}m) · ${liveStatus} · PAPER: ${dataLabel} · RESEARCH: ${qualityLabel} · ${ingestion}`;
    document.getElementById('paper-repair-impact').textContent = `Paper impact: ${blockingDataState ? 'BLOCKED — live paper data unavailable' : 'NOT BLOCKED — paper feed independent'}`;
    document.getElementById('research-repair-detail').textContent = `Research repair: ${s.research_repair_status || 'idle'}`;
    document.getElementById('research-repair-progress').textContent = `Progress: ${s.candle_ingestion_progress || 'none'} · research quality: ${quality}`;
    document.getElementById('balance').textContent = `$${s.paper_balance.toFixed(2)}`;
    document.getElementById('tick-info').textContent = `tick ${s.tick_count}`;

    const trades = s.trade_history || [];
    const totalPnl = trades.reduce((a, t) => a + (t.net_pnl || 0), 0);
    const pnlEl = document.getElementById('pnl');
    const baseBal = Math.max((s.paper_balance || 0) - totalPnl, 1);
    const pnlPct = (totalPnl / baseBal) * 100;
    pnlEl.textContent = `${totalPnl >= 0 ? '+' : ''}$${totalPnl.toFixed(2)} (${pnlPct >= 0 ? '+' : ''}${pnlPct.toFixed(2)}%)`;
    pnlEl.className = 'val ' + (totalPnl >= 0 ? 'pos' : 'neg');
    document.getElementById('trades-info').textContent = `${trades.length} closed fills`;

    const positions = Object.values(s.positions || {});
    if (positions.length > 0 && positions[0].qty > 0) {
      const p = positions[0];
      document.getElementById('pos-qty').textContent = `${p.qty.toFixed(4)} BTC`;
      document.getElementById('pos-detail').textContent = `Entry $${p.entry_price.toFixed(2)} · Funding $${(p.funding_pnl||0).toFixed(2)}`;
    } else {
      document.getElementById('pos-qty').textContent = 'Flat';
      document.getElementById('pos-detail').textContent = 'No open position';
    }

    document.getElementById('jepa-regime').textContent = s.jepa_regime || 'Unknown';
    const unc = s.jepa_uncertainty != null ? s.jepa_uncertainty.toFixed(4) : 'n/a';
    document.getElementById('jepa-sub').textContent = `samples ${s.jepa_samples} · unc ${unc}`;
    const staged = s.staged_research || {};
    const researchState = staged.phase === 'running' || (s.backtest_cycle_status || '').toLowerCase().includes('running')
      ? 'RUNNING' : (staged.phase || s.backtest_cycle_status || 'IDLE').toUpperCase();
    document.getElementById('research-state').textContent = researchState;
    document.getElementById('research-stage').textContent = `stage ${staged.current_stage_name || staged.current_stage || 'idle'}`;
    document.getElementById('research-trigger').textContent = `trigger ${s.research_trigger_reason || 'scheduled'}`;
    const stageRows = ['entry_finalists','exit_ratchet_finalists','entry_exit_grid_combinations','risk_refinement','full_window_selection'];
    const stageMap = Object.fromEntries((staged.stages || []).map(x => [x.stage_name, x]));
    document.getElementById('research-stages').innerHTML = stageRows.map(name => {
      const row = stageMap[name];
      const active = (staged.current_stage_name || staged.current_stage) === name;
      const state = active ? 'RUNNING' : (row ? 'DONE' : 'WAITING');
      const detail = row ? `${row.candidates_evaluated}/${row.candidates_requested} eval · ${row.finalist_count} finalists · ${row.trade_count} trades` : 'no results yet';
      return `<div><span style="color:${active ? '#60a5fa' : (row ? '#4ade80' : 'var(--muted)')}">${state}</span> · ${name} · ${detail}</div>`;
    }).join('');

    renderTrades('trades-body', trades);
    if (s.active_paper_config_type === 'alternative_grid' && s.active_paper_alternative_params) {
      const p = s.active_paper_alternative_params;
      const entries = (p.entries || []).map(x => Object.keys(x)[0] || '?').join(' + ') || '?';
      const exits = (p.exits || []).map(x => typeof x === 'string' ? x : Object.keys(x)[0] || '?').join(' + ') || '?';
      document.getElementById('active-strat').textContent = `PAPER EXECUTOR: alternative_grid · candidate ${s.active_candidate_id || 'unattributed'} · Entries [${entries}] · Exits [${exits}]`;
    } else {
      document.getElementById('active-strat').textContent = `PAPER EXECUTOR: legacy StrategyParams · candidate ${s.active_candidate_id || 'unattributed'} · ${s.active_strategy || 'not configured'}`;
    }
    const promotion = staged.promotion_status || 'NOT_ATTEMPTED';
    const promoted = promotion === 'PROMOTED' || promotion === 'promoted';
    const fw = staged.full_window || {};
    const pm = `status ${promotion} · candidate ${staged.promotion_candidate_id || 'none'} · return ${Number.isFinite(fw.total_return_pct) ? fw.total_return_pct.toFixed(2) + '%' : '--'} · DD ${Number.isFinite(fw.max_drawdown_pct) ? fw.max_drawdown_pct.toFixed(2) + '%' : '--'} · trades ${fw.trade_count ?? '--'} · ${staged.promotion_detail || 'No promotion attempted'}`;
    document.getElementById('promotion-summary').textContent = promoted ? `PROMOTED · ${pm}` : pm;
    const cbody = document.getElementById('candidates-body');
    const cands = s.top_candidates || [];
    if (cands.length > 0) {
      cbody.innerHTML = cands.map((c, idx) => {
        const cls = c.return_pct >= 0 ? 'pos' : 'neg';
        return `<tr><td>${idx+1}</td><td>${c.classification || 'SOFT_EVIDENCE'}</td><td class="${cls}">${c.return_pct >= 0 ? '+' : ''}${c.return_pct.toFixed(2)}%</td><td>${c.drawdown_pct.toFixed(2)}%</td><td>${(c.cum_loss_pct || 0).toFixed(2)}%</td><td>${Number.isFinite(c.profit_factor) ? c.profit_factor.toFixed(2) : 'n/a'}</td><td>${c.win_rate_pct.toFixed(1)}%</td><td>${c.campaigns}</td><td>${c.trades ?? c.campaigns}</td><td>${c.entries}</td><td>${c.exits}</td></tr>`;
      }).join('');
    } else {
      cbody.innerHTML = '<tr><td colspan="11" style="color:var(--muted)">No candidates yet</td></tr>';
    }
    if (s.trader_24h) {
      const t = s.trader_24h;
      const tBadge = document.getElementById('t24-badge');
      tBadge.textContent = t.running ? 'RUNNING' : 'STOPPED';
      tBadge.className = 'badge ' + (t.running ? 'ok' : 'warn');
      const money = (v) => v == null ? '--' : `$${Number(v).toFixed(2)}`;
      document.getElementById('t24-balance').textContent = money(t.wallet_balance);
      document.getElementById('t24-tick-info').textContent = `available $${t.available_balance == null ? '--' : Number(t.available_balance).toFixed(2)} · margin $${t.position_margin == null ? '--' : Number(t.position_margin).toFixed(2)} · tick ${t.tick_count || 0}`;
      const tPnl = document.getElementById('t24-pnl');
      tPnl.textContent = `${t.pnl >= 0 ? '+' : ''}$${t.pnl.toFixed(2)} (${t.pnl_pct >= 0 ? '+' : ''}${t.pnl_pct.toFixed(2)}%)`;
      tPnl.className = 'val ' + (t.pnl >= 0 ? 'pos' : 'neg');
      const tTrades = t.trades || [];
      document.getElementById('t24-trades-info').textContent = `${tTrades.length} closed fills`;
      if (t.position_open) {
        document.getElementById('t24-pos').textContent = `${t.position_qty.toFixed(4)} BTC`;
        document.getElementById('t24-pos-detail').textContent = `${t.position_side || 'LONG'} · Mark ${money(t.mark_price)} · uPnL ${money(t.unrealized_pnl)} · Liq ${money(t.liquidation_price)} · Bankruptcy ${money(t.bankruptcy_price)}`;
      } else {
        document.getElementById('t24-pos').textContent = 'Flat';
        document.getElementById('t24-pos-detail').textContent = 'No open position';
      }
      const secs = t.next_update_secs || 0;
      const hrs = Math.floor(secs / 3600);
      const mins = Math.floor((secs % 3600) / 60);
      const rem = secs % 60;
      document.getElementById('t24-next').textContent = secs === 0 ? 'Ready' : `${hrs}h ${mins}m ${rem}s`;
      document.getElementById('t24-status').textContent = t.status_message || '';
      document.getElementById('t24-strat').textContent = t.active_strategy || 'None';
      renderTrades('t24-trades-body', tTrades);
    }
  } catch (e) {}
}
refresh();
setInterval(refresh, 2000);
</script>
</body>
</html>
"#;

fn summarize_variants(items: &[serde_json::Value]) -> String {
    items
        .iter()
        .map(|v| {
            v.as_object()
                .and_then(|o| o.keys().next().cloned())
                .or_else(|| v.as_str().map(str::to_string))
                .unwrap_or_else(|| "?".into())
        })
        .collect::<Vec<_>>()
        .join(" + ")
}

/// Dashboard candidates must represent an observed execution opportunity, not
/// an unevaluated/no-op row emitted by exploratory staged research.  Weak
/// evidence remains useful when it has at least one campaign/trade; zero-trade
/// rows belong in diagnostics only and must never be labelled "Top".
fn is_dashboard_candidate(metrics: &serde_json::Value) -> bool {
    let campaigns = metrics
        .get("campaign_count")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let trades = metrics
        .get("trade_count")
        .and_then(serde_json::Value::as_u64)
        .or_else(|| {
            metrics
                .get("fill_count")
                .and_then(serde_json::Value::as_u64)
        })
        .unwrap_or(0);
    campaigns > 0 && trades > 0
}

fn current_candidates_are_visible(
    phase: tr_strategy::staged_telemetry::StagedResearchPhase,
    cycle_status: &str,
) -> bool {
    phase == tr_strategy::staged_telemetry::StagedResearchPhase::Completed
        && cycle_status.starts_with("Completed")
}

fn staged_manual_promotion_eligibility(
    telemetry: &tr_strategy::staged_telemetry::StagedResearchTelemetry,
    pending: bool,
) -> (bool, String) {
    use tr_strategy::staged_telemetry::{StagedPromotionStatus, StagedResearchOutcome};
    if telemetry.promotion_status == StagedPromotionStatus::Promoted {
        return (false, "candidate is already promoted".to_string());
    }
    if telemetry.outcome == StagedResearchOutcome::Promotable {
        if !pending {
            return (
                false,
                "qualified staged winner has no pending promotion evidence".to_string(),
            );
        }
        return (
            true,
            "qualified staged winner is eligible for manual promotion".to_string(),
        );
    }
    (false, telemetry.promotion_detail.clone())
}

#[allow(clippy::collapsible_if)]
fn load_active_and_top_candidates(
    config_root: &std::path::Path,
    show_current_candidates: bool,
) -> (String, Vec<serde_json::Value>) {
    let paper_path = config_root
        .join("strategies")
        .join("US-BTCUSDT")
        .join("paper.json");
    let active_strategy = std::fs::read_to_string(&paper_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .and_then(|v| {
            let alt = v.get("alternative_params")?;
            // The UI must not call a malformed/stale paper file active.  The
            // runner applies this same promotion-shape validation on reload;
            // mirror it here so status cannot contradict execution.
            let params: tr_strategy::AlternativeGridParams =
                serde_json::from_value(alt.clone()).ok()?;
            params.validate_for_promotion().ok()?;
            let entries = summarize_variants(alt.get("entries")?.as_array()?);
            let exits = summarize_variants(alt.get("exits")?.as_array()?);
            let fast = alt
                .get("safety_ema_fast")
                .and_then(|x| x.as_u64())
                .unwrap_or(0);
            let slow = alt
                .get("safety_ema_slow")
                .and_then(|x| x.as_u64())
                .unwrap_or(0);
            Some(format!(
                "Entries: [{entries}] · Exits: [{exits}] · Safety EMA: {fast}/{slow}"
            ))
        })
        .unwrap_or_else(|| "No active alternative_params in paper.json".into());

    let research_dir = config_root.join("research");
    let mut latest: Option<(std::time::SystemTime, PathBuf)> = None;
    if let Ok(entries) = std::fs::read_dir(&research_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.starts_with("staged-backtest-BTCUSDT-") && name.ends_with(".json") {
                if let Ok(meta) = entry.metadata() {
                    if let Ok(mtime) = meta.modified() {
                        if latest.as_ref().is_none_or(|(t, _)| mtime > *t) {
                            latest = Some((mtime, path));
                        }
                    }
                }
            }
        }
    }
    let mut top_candidates = Vec::new();
    if !show_current_candidates {
        return (active_strategy, top_candidates);
    }
    if let Some((_, path)) = latest {
        if let Ok(raw) = std::fs::read_to_string(&path) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
                if let Some(arr) = v.get("combination_search").and_then(|x| x.as_array()) {
                    let mut list: Vec<(f64, serde_json::Value)> = arr
                        .iter()
                        .filter_map(|c| {
                            let m = c.get("metrics")?;
                            let ret = m.get("total_return_pct")?.as_f64()?;
                            let dd = m.get("max_drawdown_pct")?.as_f64()?;
                            let pf = m.get("profit_factor")?.as_f64()?;
                            let wr = m.get("win_rate_pct")?.as_f64()?;
                            let camp = m.get("campaign_count")?.as_u64()?;
                            let trades = m
                                .get("trade_count")
                                .and_then(|v| v.as_u64())
                                .or_else(|| m.get("fill_count").and_then(|v| v.as_u64()))
                                .unwrap_or(0);
                            // Preserve weak evidence for diagnosis, but never
                            // put a no-op/zero-trade row in the Top Candidates
                            // API. Those rows remain available in the staged
                            // report for diagnostics.
                            if !is_dashboard_candidate(m) {
                                return None;
                            }
                            // Only hard safety failures are excluded beyond
                            // the no-op filter above.
                            let liquidated = c
                                .get("result")
                                .and_then(|result| result.get("trades"))
                                .and_then(|trades| trades.as_array())
                                .is_some_and(|trades| {
                                    trades.iter().any(|trade| {
                                        trade.get("reason").and_then(|r| r.as_str())
                                            == Some("LIQUIDATION")
                                    })
                                });
                            let structural_invalid = c
                                .get("params")
                                .and_then(|params| {
                                    serde_json::from_value::<tr_strategy::AlternativeGridParams>(
                                        params.clone(),
                                    )
                                    .ok()
                                })
                                .is_none_or(|params| params.validate_for_promotion().is_err());
                            if !ret.is_finite()
                                || !dd.is_finite()
                                || !pf.is_finite()
                                || !(0.0..tr_strategy::MAX_FULL_WINDOW_DRAWDOWN_PCT).contains(&dd)
                                || liquidated
                                || structural_invalid
                            {
                                return None;
                            }
                            let classification = if ret <= 0.0
                                || pf < 1.0
                                || camp < tr_strategy::MIN_BACKTEST_TRADES as u64
                                || m.get("weak_evidence")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(false)
                            {
                                "SOFT_EVIDENCE"
                            } else {
                                "QUALIFIED_METRICS"
                            };
                            let cum_loss_pct = if pf > 1.0 && ret > 0.0 {
                                ret / (pf - 1.0)
                            } else if pf < 1.0 && ret < 0.0 {
                                ret.abs() / (1.0 - pf)
                            } else {
                                0.0
                            };
                            let p = c.get("params")?;
                            let entries = summarize_variants(p.get("entries")?.as_array()?);
                            let exits = summarize_variants(p.get("exits")?.as_array()?);
                            Some((
                                ret,
                                serde_json::json!({
                                    "return_pct": ret,
                                    "drawdown_pct": dd,
                                    "cum_loss_pct": cum_loss_pct,
                                    "profit_factor": pf,
                                    "win_rate_pct": wr,
                                    "campaigns": camp,
                                    "trades": trades,
                                    "entries": entries,
                                    "exits": exits,
                                    "classification": classification,
                                }),
                            ))
                        })
                        .collect();
                    list.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
                    top_candidates = list.into_iter().take(6).map(|(_, row)| row).collect();
                }
            }
        }
    }
    (active_strategy, top_candidates)
}

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn has_open_position(snap: &tr_strategy::BotSnapshot) -> bool {
    snap.position_qty > 0.0 || snap.positions.values().any(|p| p.qty > 0.0)
}

fn maybe_update_24h_strategy(
    config_root: &std::path::Path,
    config_root_24h: &std::path::Path,
    snap_24h: &tr_strategy::BotSnapshot,
    last_update_24h: &AtomicU64,
) -> bool {
    if has_open_position(snap_24h) {
        return false;
    }
    let src = config_root
        .join("strategies")
        .join("US-BTCUSDT")
        .join("paper.json");
    if !src.exists() {
        return false;
    }
    let dst = config_root_24h
        .join("strategies")
        .join("US-BTCUSDT")
        .join("paper.json");
    let now = now_epoch_secs();
    let last = last_update_24h.load(Ordering::Relaxed);
    let has_active = dst.exists() && !snap_24h.status_message.contains("waiting for a qualified");
    if !has_active {
        last_update_24h.store(0, Ordering::Relaxed);
    }
    if has_active && last > 0 && now.saturating_sub(last) < STRATEGY_UPDATE_INTERVAL_SECS {
        return false;
    }
    if let Some(parent) = dst.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if std::fs::copy(&src, &dst).is_ok() {
        last_update_24h.store(now, Ordering::Relaxed);
        return true;
    }
    false
}

fn build_trader_24h_status(
    snap_24h: &tr_strategy::BotSnapshot,
    config_root_24h: &std::path::Path,
    last_update_24h: &AtomicU64,
) -> serde_json::Value {
    let reconciled_trades: Vec<serde_json::Value> = snap_24h
        .trade_history
        .iter()
        .map(|trade| {
            // Historical records predate the centralized ledger. Recompute
            // their USDT-linear long PnL from fills and persisted costs so
            // old rows use the same accounting displayed for new rows.
            let gross = trade.qty * (trade.exit_price - trade.entry_price);
            let costs = if trade.costs.is_finite() && trade.costs >= 0.0 {
                trade.costs
            } else {
                0.0
            };
            let net = gross - costs;
            let margin = trade.qty * trade.entry_price / tr_data::ISOLATED_LEVERAGE as f64;
            serde_json::json!({
                "entry_time": trade.entry_time,
                "exit_time": trade.exit_time,
                "entry_price": trade.entry_price,
                "exit_price": trade.exit_price,
                "qty": trade.qty,
                "gross_pnl": gross,
                "costs": costs,
                "net_pnl": net,
                "return_pct": if margin > 0.0 { net / margin * 100.0 } else { 0.0 },
                "reason": trade.reason,
                "strategy_snapshot": trade.strategy_snapshot,
            })
        })
        .collect();
    let pnl: f64 = reconciled_trades
        .iter()
        .filter_map(|trade| trade.get("net_pnl").and_then(|value| value.as_f64()))
        .sum();
    let open_pos = snap_24h.positions.values().find(|p| p.qty > 0.0);
    let pnl_pct = (pnl / tr_strategy::DEFAULT_TESTING_BALANCE) * 100.0;
    let position_open = open_pos.is_some() || snap_24h.position_qty > 0.0;
    let position_side = if position_open { Some("LONG") } else { None };
    let position_qty = open_pos.map(|p| p.qty).unwrap_or(snap_24h.position_qty);
    let position_entry_price = open_pos.map(|p| p.entry_price).unwrap_or(0.0);
    let (active_strategy, _) = load_active_and_top_candidates(config_root_24h, true);
    let last = last_update_24h.load(Ordering::Relaxed);
    let next_update_secs = if last == 0 {
        0
    } else {
        STRATEGY_UPDATE_INTERVAL_SECS.saturating_sub(now_epoch_secs().saturating_sub(last))
    };

    serde_json::json!({
        "running": snap_24h.running,
        "tick_count": snap_24h.tick_count,
        "wallet_balance": snap_24h
            .margin
            .map(|m| m.wallet_balance_after_costs)
            .or(Some(snap_24h.paper_balance)),
        "available_balance": snap_24h
            .margin
            .map(|m| m.available_balance)
            .or(Some(snap_24h.paper_balance)),
        "position_margin": snap_24h.margin.map(|m| m.isolated_margin),
        "mark_price": snap_24h.mark_price,
        "unrealized_pnl": snap_24h.margin.map(|m| m.unrealized_pnl),
        "maintenance_margin": snap_24h.margin.map(|m| m.maintenance_margin),
        "liquidation_price": snap_24h.margin.map(|m| m.liquidation_price),
        "bankruptcy_price": snap_24h.margin.map(|m| m.bankruptcy_price),
        "pnl": pnl,
        "pnl_pct": pnl_pct,
        "position_open": position_open,
        "position_side": position_side,
        "position_qty": position_qty,
        "position_entry_price": position_entry_price,
        "active_strategy": active_strategy,
        "next_update_secs": next_update_secs,
        "status_message": snap_24h.status_message,
        "trades": reconciled_trades,
    })
}

async fn spawn_web_gui(
    runner: PaperTradingRunner,
    runner_24h: PaperTradingRunner,
    config_root: PathBuf,
    config_root_24h: PathBuf,
    last_update_24h: Arc<AtomicU64>,
    port: u16,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let addr = format!("127.0.0.1:{port}");
    let Ok(listener) = tokio::net::TcpListener::bind(&addr).await else {
        eprintln!("warning: could not bind web GUI on http://{addr}");
        return;
    };
    println!("web GUI listening on http://{addr}");
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                continue;
            };
            let runner = runner.clone();
            let runner_24h = runner_24h.clone();
            let config_root = config_root.clone();
            let config_root_24h = config_root_24h.clone();
            let last_update_24h = last_update_24h.clone();
            tokio::spawn(async move {
                let mut buf = [0_u8; 1024];
                let n = match stream.read(&mut buf).await {
                    Ok(n) if n > 0 => n,
                    Ok(_) => return,
                    Err(error) => {
                        eprintln!("paper bot HTTP request read failed: {error}");
                        return;
                    }
                };
                let req = String::from_utf8_lossy(&buf[..n]);
                let (status, ctype, body) = if req.starts_with("POST /api/start") {
                    runner.start();
                    runner_24h.start();
                    ("200 OK", "application/json", r#"{"ok":true}"#.to_string())
                } else if req.starts_with("POST /api/stop") {
                    runner.stop();
                    runner_24h.stop();
                    ("200 OK", "application/json", r#"{"ok":true}"#.to_string())
                } else if req.starts_with("POST /api/run-research-now") {
                    runner.trigger_backtest();
                    ("202 Accepted", "application/json", r#"{"ok":true,"message":"Research cycle queued; existing safety and in-flight guards remain active."}"#.to_string())
                } else if req.starts_with("POST /api/promote-staged") {
                    let snap = runner.get_snapshot();
                    let (eligible, reason) = staged_manual_promotion_eligibility(
                        &snap.staged_research,
                        snap.staged_promotion_pending,
                    );
                    if !eligible {
                        (
                            "409 Conflict",
                            "application/json",
                            serde_json::json!({"ok":false,"eligible":false,"message":reason})
                                .to_string(),
                        )
                    } else {
                        runner.promote_pending_staged();
                        (
                            "202 Accepted",
                            "application/json",
                            serde_json::json!({"ok":true,"eligible":true,"message":reason})
                                .to_string(),
                        )
                    }
                } else if req.starts_with("POST /api/apply-latest-24h") {
                    let snap_24h = runner_24h.get_snapshot();
                    if has_open_position(&snap_24h) {
                        (
                            "409 Conflict",
                            "application/json",
                            r#"{"ok":false,"message":"Close the 24h paper position before applying a new strategy."}"#.to_string(),
                        )
                    } else {
                        last_update_24h.store(0, Ordering::Relaxed);
                        if maybe_update_24h_strategy(
                            &config_root,
                            &config_root_24h,
                            &snap_24h,
                            &last_update_24h,
                        ) {
                            runner_24h.force_tick();
                            (
                                "200 OK",
                                "application/json",
                                r#"{"ok":true,"message":"Latest eligible strategy applied."}"#
                                    .to_string(),
                            )
                        } else {
                            (
                                "404 Not Found",
                                "application/json",
                                r#"{"ok":false,"message":"No latest eligible strategy is available."}"#.to_string(),
                            )
                        }
                    }
                } else if req.starts_with("GET /api/snapshot") || req.starts_with("GET /api/status")
                {
                    let snap = runner.get_snapshot();
                    let snap_24h = runner_24h.get_snapshot();
                    let show_current_candidates = current_candidates_are_visible(
                        snap.staged_research.phase,
                        &snap.backtest_cycle_status,
                    );
                    let (active_strategy, top_candidates) =
                        load_active_and_top_candidates(&config_root, show_current_candidates);
                    let trader_24h =
                        build_trader_24h_status(&snap_24h, &config_root_24h, &last_update_24h);
                    let mut val =
                        serde_json::to_value(&snap).unwrap_or_else(|_| serde_json::json!({}));
                    if let Some(obj) = val.as_object_mut() {
                        obj.insert("active_strategy".into(), serde_json::json!(active_strategy));
                        obj.insert("top_candidates".into(), serde_json::json!(top_candidates));
                        obj.insert("trader_24h".into(), trader_24h);
                    }
                    let json = serde_json::to_string(&val).unwrap_or_else(|_| "{}".into());
                    ("200 OK", "application/json", json)
                } else {
                    (
                        "200 OK",
                        "text/html; charset=utf-8",
                        DASHBOARD_HTML.to_string(),
                    )
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let Some(cfg) = parse_args().map_err(|err| format!("{err} (try --help)"))? else {
        return Ok(());
    };

    std::fs::create_dir_all(&cfg.config_root)?;
    let config_root_24h = cfg.config_root.join("paper_24h");
    std::fs::create_dir_all(&config_root_24h)?;
    println!(
        "starting Bybit BTCUSDT paper bot (config_root={}, tick_secs={}, paper_only={})",
        cfg.config_root.display(),
        cfg.tick_secs,
        tr_data::PAPER_ONLY
    );

    let runner = PaperTradingRunner::spawn(cfg.config_root.clone(), cfg.tick_secs);
    let runner_24h = PaperTradingRunner::spawn(config_root_24h.clone(), cfg.tick_secs);
    let last_update_24h = Arc::new(AtomicU64::new(0));
    let initial_24h = runner_24h.get_snapshot();
    maybe_update_24h_strategy(
        &cfg.config_root,
        &config_root_24h,
        &initial_24h,
        &last_update_24h,
    );
    let initial = runner.get_snapshot();
    print_snapshot(&initial);

    if cfg.once {
        runner.force_tick();
        runner_24h.force_tick();
        tokio::time::sleep(Duration::from_secs(2)).await;
        let snap = runner.get_snapshot();
        let snap_24h = runner_24h.get_snapshot();
        maybe_update_24h_strategy(
            &cfg.config_root,
            &config_root_24h,
            &snap_24h,
            &last_update_24h,
        );
        print_snapshot(&snap);
        runner.stop();
        runner_24h.stop();
        return Ok(());
    }

    spawn_web_gui(
        runner.clone(),
        runner_24h.clone(),
        cfg.config_root.clone(),
        config_root_24h.clone(),
        last_update_24h.clone(),
        cfg.port,
    )
    .await;

    let mut last_tick_count = initial.tick_count;
    let mut last_status = initial.status_message;
    let mut last_tick_24h = runner_24h.get_snapshot().tick_count;
    let mut poll = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                println!("shutdown requested; stopping paper bot");
                runner.shutdown();
                runner_24h.shutdown();
                break;
            }
            _ = poll.tick() => {
                let snap = runner.get_snapshot();
                if snap.tick_count != last_tick_count || snap.status_message != last_status {
                    print_snapshot(&snap);
                    last_tick_count = snap.tick_count;
                    last_status = snap.status_message;
                }
                let snap_24h = runner_24h.get_snapshot();
                if snap_24h.running && snap_24h.tick_count != last_tick_24h {
                    last_tick_24h = snap_24h.tick_count;
                    maybe_update_24h_strategy(
                        &cfg.config_root,
                        &config_root_24h,
                        &snap_24h,
                        &last_update_24h,
                    );
                }
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        DASHBOARD_HTML, current_candidates_are_visible, is_dashboard_candidate,
        staged_manual_promotion_eligibility,
    };
    use serde_json::json;

    #[test]
    fn dashboard_excludes_zero_trade_no_op_rows_but_keeps_sparse_evidence() {
        assert!(!is_dashboard_candidate(&json!({
            "campaign_count": 0,
            "trade_count": 0
        })));
        assert!(!is_dashboard_candidate(&json!({
            "campaign_count": 1,
            "trade_count": 0
        })));
        assert!(is_dashboard_candidate(&json!({
            "campaign_count": 1,
            "trade_count": 1,
            "weak_evidence": true
        })));
        assert!(is_dashboard_candidate(&json!({
            "campaign_count": 2,
            "trade_count": 3
        })));
        assert!(is_dashboard_candidate(&json!({
            "campaign_count": 1,
            "fill_count": 1,
            "weak_evidence": true
        })));
    }

    #[test]
    fn stale_candidates_are_hidden_during_running_or_failed_cycle() {
        use tr_strategy::staged_telemetry::StagedResearchPhase;

        assert!(!current_candidates_are_visible(
            StagedResearchPhase::Running,
            "Running backtest cycle..."
        ));
        assert!(!current_candidates_are_visible(
            StagedResearchPhase::Failed,
            "Research failed: timeout"
        ));
        assert!(current_candidates_are_visible(
            StagedResearchPhase::Completed,
            "Completed (2 watchlist)"
        ));
    }

    #[test]
    fn dashboard_contains_authoritative_promotion_summary() {
        assert!(DASHBOARD_HTML.contains("promotion-summary"));
        assert!(DASHBOARD_HTML.contains("promotion_candidate_id"));
        assert!(DASHBOARD_HTML.contains("promotion_detail"));
    }

    #[test]
    fn dashboard_uses_authoritative_market_data_taxonomy() {
        for state in [
            "live_paper_cache",
            "exact_paper_cache_delta_retry",
            "paper_cache_stale",
            "paper_cache_unavailable",
            "exact_cache",
            "live_delta_retry",
            "historical_repair",
            "stale_execution_quote",
            "corruption",
        ] {
            assert!(DASHBOARD_HTML.contains(state));
        }
        assert!(DASHBOARD_HTML.contains("s.paper_market_data_status"));
        assert!(DASHBOARD_HTML.contains("s.research_data_status"));
        assert!(DASHBOARD_HTML.contains("s.research_repair_status"));
    }

    #[test]
    fn manual_promotion_reports_exact_eligibility_reason() {
        use tr_strategy::staged_telemetry::{
            StagedPromotionStatus, StagedResearchOutcome, StagedResearchTelemetry,
        };
        let mut telemetry = StagedResearchTelemetry::default();
        telemetry.outcome = StagedResearchOutcome::Promotable;
        assert!(staged_manual_promotion_eligibility(&telemetry, true).0);
        let (eligible, reason) = staged_manual_promotion_eligibility(&telemetry, false);
        assert!(!eligible);
        assert_eq!(
            reason,
            "qualified staged winner has no pending promotion evidence"
        );
        telemetry.outcome = StagedResearchOutcome::NoData;
        telemetry.promotion_detail = "DD gate failed: 5.1%".into();
        let (eligible, reason) = staged_manual_promotion_eligibility(&telemetry, true);
        assert!(!eligible);
        assert_eq!(reason, "DD gate failed: 5.1%");
        telemetry.promotion_status = StagedPromotionStatus::Promoted;
        assert_eq!(
            staged_manual_promotion_eligibility(&telemetry, true).1,
            "candidate is already promoted"
        );
    }
}
