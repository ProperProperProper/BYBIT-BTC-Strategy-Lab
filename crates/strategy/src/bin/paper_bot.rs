use std::path::PathBuf;
use std::time::Duration;
use tr_strategy::PaperTradingRunner;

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
      <span class="badge" id="run-badge">...</span>
    </div>
  </div>

  <div class="grid">
    <div class="card">
      <div class="label">Wallet Balance</div>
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
  </div>

  <div class="card" style="margin-bottom:16px">
    <div class="label">Recent Paper Trades</div>
    <table>
      <thead><tr><th>Entry</th><th>Exit</th><th>Qty</th><th>Entry $</th><th>Exit $</th><th>Net PnL</th><th>Reason</th></tr></thead>
      <tbody id="trades-body"><tr><td colspan="7" style="color:var(--muted)">No trades yet</td></tr></tbody>
    </table>
  </div>
</div>
<script>
let isRunning = false;
async function toggleBot() {
  await fetch(isRunning ? '/api/stop' : '/api/start', { method: 'POST' });
  setTimeout(refresh, 250);
}
async function refresh() {
  try {
    const r = await fetch('/api/snapshot');
    const s = await r.json();
    isRunning = !!s.running;
    const btn = document.getElementById('toggle-btn');
    btn.textContent = isRunning ? 'Stop Bot' : 'Start Bot';
    const badge = document.getElementById('run-badge');
    badge.textContent = s.running ? 'RUNNING' : 'STOPPED';
    badge.className = 'badge ' + (s.running ? 'ok' : 'warn');
    document.getElementById('status').textContent = `${s.active_symbol} (${s.active_interval}m) · ${s.status_message}`;
    document.getElementById('balance').textContent = `$${s.paper_balance.toFixed(2)}`;
    document.getElementById('tick-info').textContent = `tick ${s.tick_count}`;

    const trades = s.trade_history || [];
    const totalPnl = trades.reduce((a, t) => a + (t.net_pnl || 0), 0);
    const pnlEl = document.getElementById('pnl');
    pnlEl.textContent = `${totalPnl >= 0 ? '+' : ''}$${totalPnl.toFixed(2)}`;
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

    const tbody = document.getElementById('trades-body');
    if (trades.length > 0) {
      tbody.innerHTML = trades.slice(-10).reverse().map(t => {
        const cls = t.net_pnl >= 0 ? 'pos' : 'neg';
        return `<tr><td>${t.entry_time}</td><td>${t.exit_time}</td><td>${t.qty.toFixed(4)}</td><td>$${t.entry_price.toFixed(2)}</td><td>$${t.exit_price.toFixed(2)}</td><td class="${cls}">${t.net_pnl >= 0 ? '+' : ''}$${t.net_pnl.toFixed(2)}</td><td>${t.reason}</td></tr>`;
      }).join('');
    }
  } catch (e) {}
}
refresh();
setInterval(refresh, 2000);
</script>
</body>
</html>
"#;

async fn spawn_web_gui(runner: PaperTradingRunner, port: u16) {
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
            tokio::spawn(async move {
                let mut buf = [0_u8; 1024];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let (status, ctype, body) = if req.starts_with("POST /api/start") {
                    runner.start();
                    ("200 OK", "application/json", r#"{"ok":true}"#.to_string())
                } else if req.starts_with("POST /api/stop") {
                    runner.stop();
                    ("200 OK", "application/json", r#"{"ok":true}"#.to_string())
                } else if req.starts_with("GET /api/snapshot") {
                    let snap = runner.get_snapshot();
                    let json = serde_json::to_string(&snap).unwrap_or_else(|_| "{}".into());
                    ("200 OK", "application/json", json)
                } else {
                    ("200 OK", "text/html; charset=utf-8", DASHBOARD_HTML.to_string())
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
    println!(
        "starting Bybit BTCUSDT paper bot (config_root={}, tick_secs={}, paper_only={})",
        cfg.config_root.display(),
        cfg.tick_secs,
        tr_data::PAPER_ONLY
    );

    let runner = PaperTradingRunner::spawn(cfg.config_root, cfg.tick_secs);
    let initial = runner.get_snapshot();
    print_snapshot(&initial);

    if cfg.once {
        runner.force_tick();
        tokio::time::sleep(Duration::from_secs(2)).await;
        let snap = runner.get_snapshot();
        print_snapshot(&snap);
        runner.stop();
        return Ok(());
    }

    spawn_web_gui(runner.clone(), cfg.port).await;

    let mut last_tick_count = initial.tick_count;
    let mut last_status = initial.status_message;
    let mut poll = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                println!("shutdown requested; stopping paper bot");
                runner.stop();
                break;
            }
            _ = poll.tick() => {
                let snap = runner.get_snapshot();
                if snap.tick_count != last_tick_count || snap.status_message != last_status {
                    print_snapshot(&snap);
                    last_tick_count = snap.tick_count;
                    last_status = snap.status_message;
                }
            }
        }
    }

    Ok(())
}
