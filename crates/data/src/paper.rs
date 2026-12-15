use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use tracing::error;

fn is_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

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

    let bare_host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);

    if let Ok(ip) = bare_host.parse::<IpAddr>() {
        if is_loopback_ip(ip) {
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

    if addrs.is_empty() {
        let msg = format!(
            "⚠️ SECURITY ALERT: Host resolution returned no addresses for '{host}'. Blocked as potential unauthorized destination."
        );
        eprintln!("{msg}");
        error!("{msg}");
        bail!(msg);
    }

    for sa in addrs {
        if !is_loopback_ip(sa.ip()) {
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

/// Bybit trading environment: Simulation (Paper) vs Real (Live).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum TradeEnv {
    #[default]
    Simulate = 0,
    Real = 1,
}

impl TradeEnv {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Simulate => "Bybit Paper Trading (Simulation)",
            Self::Real => "Bybit Live Trading",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_loopback_handles_ipv6_and_ipv4_mapped_literals() {
        assert!(validate_loopback_only("http://127.0.0.1:8080").is_ok());
        assert!(validate_loopback_only("http://[::1]:8080").is_ok());
        assert!(validate_loopback_only("http://[::ffff:127.0.0.1]:8080").is_ok());
        assert!(validate_loopback_only("http://[::ffff:8.8.8.8]:8080").is_err());
        assert!(validate_loopback_only("http://[2001:4860:4860::8888]:8080").is_err());
    }

    #[test]
    fn trade_env_labels_use_bybit_branding() {
        assert_eq!(
            TradeEnv::Simulate.label(),
            "Bybit Paper Trading (Simulation)"
        );
        assert_eq!(TradeEnv::Real.label(), "Bybit Live Trading");
    }
}
