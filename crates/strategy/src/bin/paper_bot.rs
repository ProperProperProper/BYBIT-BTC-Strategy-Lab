use std::path::PathBuf;
use std::time::Duration;
use tr_strategy::PaperTradingRunner;

struct Config {
    config_root: PathBuf,
    tick_secs: u64,
    once: bool,
}

fn parse_args() -> Result<Option<Config>, String> {
    let mut config_root = tr_data::runtime_dir();
    let mut tick_secs = 60_u64;
    let mut once = false;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                println!(
                    "usage: paper_bot [--config-root PATH] [--tick-secs N] [--once]\n\
                     \n\
                     Options:\n\
                     \x20 --config-root PATH  Runtime/state directory (default: {})\n\
                     \x20 --tick-secs N       Tick interval in seconds (default: 60)\n\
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
