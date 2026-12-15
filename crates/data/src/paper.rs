use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use tracing::error;

/// Validates that an address or host resolves STRICTLY to a loopback address (127.0.0.1, ::1, localhost)
/// and does NOT use prohibited protocols (SSH, FTP, SMTP/email, Telnet, etc.).
pub fn validate_loopback_only(addr_str: &str) -> Result<()> {
    let trimmed = addr_str.trim();
    let lower = trimmed.to_ascii_lowercase();

    let prohibited_schemes = [
        "ssh://",
        "sftp://",
        "ftp://",
        "ftps://",
        "smtp://",
        "smtps://",
        "mailto:",
        "pop3://",
        "imap://",
        "telnet://",
        "gopher://",
        "irc://",
    ];

    for scheme in prohibited_schemes {
        if lower.starts_with(scheme) {
            let msg = format!(
                "⚠️ SECURITY ALERT: Prohibited protocol blocked: '{scheme}' in '{addr_str}'."
            );
            eprintln!("{msg}");
            error!("{msg}");
            bail!(msg);
        }
    }

    if lower.contains("webhook")
        || lower.contains("/hooks/")
        || lower.contains("discord.com/api")
        || lower.contains("slack.com/services")
    {
        let msg = format!(
            "⚠️ SECURITY ALERT: Webhooks are strictly forbidden. Attempted target: '{addr_str}'. Notifications must be strictly on desktop or in-app."
        );
        eprintln!("{msg}");
        error!("{msg}");
        bail!(msg);
    }

    let url_to_parse = if lower.contains("://") {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    };

    let parsed_url = reqwest::Url::parse(&url_to_parse).map_err(|e| {
        anyhow::anyhow!("⚠️ SECURITY ALERT: Malformed target address '{addr_str}': {e}")
    })?;

    if !parsed_url.username().is_empty() || parsed_url.password().is_some() {
        let msg = format!(
            "⚠️ SECURITY ALERT: URLs containing embedded credentials are blocked: '{addr_str}'"
        );
        eprintln!("{msg}");
        error!("{msg}");
        bail!(msg);
    }

    let host = parsed_url
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("⚠️ SECURITY ALERT: Missing host in '{addr_str}'"))?;

    if let Some(p) = parsed_url.port() {
        let prohibited_ports = [20, 21, 22, 23, 25, 465, 587, 110, 995, 143, 993];
        if prohibited_ports.contains(&p) {
            let msg = format!(
                "⚠️ SECURITY ALERT: Prohibited port {p} blocked in '{addr_str}'. SSH, FTP, and email ports are strictly prohibited."
            );
            eprintln!("{msg}");
            error!("{msg}");
            bail!(msg);
        }
    }

    if host.eq_ignore_ascii_case("localhost") {
        return Ok(());
    }

    if let Ok(ip) = host.parse::<IpAddr>() {
        if ip.is_loopback() {
            return Ok(());
        } else {
            let msg = format!("⚠️ SECURITY ALERT: Non-loopback IP {ip} blocked in '{addr_str}'.");
            eprintln!("{msg}");
            error!("{msg}");
            bail!(msg);
        }
    }

    let addrs: Vec<SocketAddr> = match format!("{host}:80").to_socket_addrs() {
        Ok(iter) => iter.collect(),
        Err(e) => {
            let msg = format!(
                "⚠️ SECURITY ALERT: Host resolution failed for '{host}': {e}. Blocked as potential unauthorized destination."
            );
            eprintln!("{msg}");
            error!("{msg}");
            bail!(msg);
        }
    };

    for sa in addrs {
        if !sa.ip().is_loopback() {
            let msg = format!(
                "⚠️ SECURITY ALERT: External host '{host}' resolved to non-loopback IP {}. Connection blocked by security firewall.",
                sa.ip()
            );
            eprintln!("{msg}");
            error!("{msg}");
            bail!(msg);
        }
    }

    Ok(())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PaperFunds {
    pub acc_id: String,
    pub trd_env: i32,
    pub total_assets: f64,
    pub cash: f64,
    pub power: f64,
    pub market_val: f64,
    pub currency: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PaperPosition {
    pub position_id: String,
    pub symbol: String,
    pub name: String,
    pub qty: f64,
    pub can_sell_qty: f64,
    pub price: f64,
    pub cost_price: f64,
    pub val: f64,
    pub pl_val: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PaperOrder {
    pub order_id: String,
    pub symbol: String,
    pub name: String,
    pub side: i32,
    pub order_type: i32,
    pub order_status: i32,
    pub qty: f64,
    pub price: f64,
    pub fill_qty: f64,
    pub fill_avg_price: f64,
    /// Signed isolated-margin cash movement for the fill.  This is not the
    /// position notional: entries consume margin and exits release margin plus
    /// realised P&L.
    #[serde(default)]
    pub cash_flow: f64,
    #[serde(default)]
    pub fee: f64,
    pub create_timestamp: i64,
    pub update_timestamp: i64,
}

/// US-QFEX trading environment: Simulation (Paper) vs Real (Live).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum TradeEnv {
    #[default]
    Simulate = 0,
    Real = 1,
}

impl TradeEnv {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Simulate => "QFEX Paper Trading (Simulation)",
            Self::Real => "QFEX Live Trading",
        }
    }
}
