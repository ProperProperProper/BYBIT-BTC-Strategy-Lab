//! Project-scoped DNS preference for native network clients.
//!
//! This deliberately does not modify `/etc/resolv.conf`, macOS network settings,
//! or any other machine-global resolver state.  Reqwest still connects to the
//! original hostname, so rustls verifies the Bybit certificate against that
//! hostname (not a resolved IP address).

use hickory_resolver::TokioResolver;
use hickory_resolver::config::{CLOUDFLARE, GOOGLE, ResolverConfig, ResolverOpts};
use hickory_resolver::net::runtime::TokioRuntimeProvider;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use std::net::SocketAddr;
use std::sync::Arc;

pub const PREFERRED_RESOLVERS: [&str; 2] = ["1.1.1.1", "8.8.8.8"];

/// Human-readable runtime telemetry.  Keep this independent of the resolver
/// implementation so the API can expose the policy without leaking internals.
pub fn telemetry() -> (&'static str, &'static str) {
    (PREFERRED_RESOLVERS[0], PREFERRED_RESOLVERS[1])
}

#[derive(Clone)]
pub struct PreferredResolver {
    inner: TokioResolver,
}

impl PreferredResolver {
    pub fn new() -> anyhow::Result<Self> {
        // Put Cloudflare first, then Google, while retaining TCP fallback for
        // truncated UDP replies. No system resolver configuration is read.
        let mut servers = ResolverConfig::udp_and_tcp(&CLOUDFLARE).into_parts().2;
        servers.extend(ResolverConfig::udp_and_tcp(&GOOGLE).into_parts().2);
        // Keep exactly the requested primary addresses ahead of their provider
        // alternates; provider alternates remain useful if a primary is down.
        servers.sort_by_key(|server| {
            let ip = server.ip.to_string();
            match ip.as_str() {
                "1.1.1.1" => 0,
                "8.8.8.8" => 1,
                "1.0.0.1" => 2,
                "8.8.4.4" => 3,
                _ => 4,
            }
        });
        let mut opts = ResolverOpts::default();
        opts.timeout = std::time::Duration::from_secs(3);
        opts.attempts = 2;
        let inner = TokioResolver::builder_with_config(
            ResolverConfig::from_name_servers(servers),
            TokioRuntimeProvider::default(),
        )
        .with_options(opts)
        .build()?;
        Ok(Self { inner })
    }

    /// Resolve a host using only the project-preferred nameservers.
    pub async fn lookup(&self, host: String) -> anyhow::Result<Vec<std::net::IpAddr>> {
        Ok(self.inner.lookup_ip(host).await?.iter().collect())
    }
}

impl Resolve for PreferredResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let resolver = self.inner.clone();
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let lookup = resolver.lookup_ip(host).await?;
            let addrs: Vec<SocketAddr> = lookup.iter().map(|ip| SocketAddr::new(ip, 0)).collect();
            if addrs.is_empty() {
                return Err("preferred DNS returned no addresses".into());
            }
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

pub fn resolver() -> anyhow::Result<Arc<PreferredResolver>> {
    Ok(Arc::new(PreferredResolver::new()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn telemetry_declares_project_scoped_preference() {
        assert_eq!(telemetry(), ("1.1.1.1", "8.8.8.8"));
    }

    #[test]
    fn resolver_is_constructible_without_system_dns_configuration() {
        assert!(PreferredResolver::new().is_ok());
    }
}
