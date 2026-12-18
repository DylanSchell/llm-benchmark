//! Host-side resolution of the SWE-bench httpbin stand-in address.
//!
//! Six `psf/requests` instances call `httpbin.org`. Live httpbin.org has drifted (863/1963's
//! official F2P pass on base against it, producing false positives), so runs must reach the
//! pinned stand-in instead. The mapping is a `docker run --add-host <host>:<addr>` flag
//! locally and a pod `hostAliases` entry in the cluster.
//!
//! The address is resolved **at startup** by a host-side DNS lookup and never hardcoded: the
//! ingress address has moved before (`192.168.213.133` → `192.168.112.98`). A failed resolve
//! costs a startup message, never a silently wrong run.

use benchmark_types::config::HttpbinConfig;
use std::net::{IpAddr, SocketAddr};
use tokio::time::{timeout, Duration};
use tracing::{info, warn};

/// How long the host DNS lookup and the liveness probe each get.
const RESOLVE_TIMEOUT_SECS: u64 = 3;
const PROBE_TIMEOUT_SECS: u64 = 3;

/// One resolved `<host>:<address>` mapping: the hostname the tests request mapped to the
/// address the stand-in answers on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpbinMapping {
    /// The hostname tests request (`httpbin.org`).
    pub host: String,
    /// The stand-in's address (an IP literal, resolved from `resolve_from` or configured).
    pub address: String,
}

impl HttpbinMapping {
    /// The value for `docker run --add-host`, `"<host>:<address>"`.
    pub fn add_host_arg(&self) -> String {
        format!("{}:{}", self.host, self.address)
    }
}

/// Resolve the httpbin mapping at startup.
///
/// * Disabled (`enabled: false` or blank host) → `None`: containers start exactly as before.
/// * `address` set → used verbatim (a hermetic local run can point at the Docker bridge
///   gateway, `172.17.0.1`).
/// * Otherwise the host-side DNS lookup of `resolve_from`; an IPv4 address is preferred.
///
/// After resolving, `https://{resolve_from}/get` is probed (the stand-in's public-LE host)
/// so a dead stand-in costs a startup message. The mapping is kept even when the probe fails:
/// pointing the tests at the stand-in's ingress is still safer than leaving them pointed at
/// live httpbin.org, which would silently produce false positives.
pub async fn resolve(cfg: &HttpbinConfig) -> Option<HttpbinMapping> {
    if !cfg.is_active() {
        if cfg.enabled {
            warn!("docker.httpbin is enabled but its host is empty; no mapping injected");
        }
        return None;
    }

    let host = cfg.host.trim().to_string();
    let override_address = cfg.address.trim();

    let address = if !override_address.is_empty() {
        override_address.to_string()
    } else {
        let resolve_from = cfg.resolve_from.trim();
        if resolve_from.is_empty() {
            warn!(
                "docker.httpbin has no address and no resolve_from; no mapping injected for {host}"
            );
            return None;
        }
        match lookup_first_address(resolve_from).await {
            Some(ip) => ip.to_string(),
            None => {
                warn!(
                    "could not resolve {} via host DNS; no mapping injected for {host} \
                     (set docker.httpbin.address for a hermetic run)",
                    resolve_from
                );
                return None;
            }
        }
    };

    // Probe the stand-in's own public host when we resolved it via DNS; an explicit override
    // (172.17.0.1) is a local-only setup with nothing to probe from the host.
    if override_address.is_empty() {
        probe_stand_in(cfg.resolve_from.trim()).await;
    }

    info!("httpbin mapping active: {host} -> {address}");
    Some(HttpbinMapping { host, address })
}

/// First address from a host-side DNS lookup of `name` (IPv4 preferred over IPv6, so a
/// dual-stack answer maps to the address containers reach most reliably).
async fn lookup_first_address(name: &str) -> Option<IpAddr> {
    let lookup = timeout(
        Duration::from_secs(RESOLVE_TIMEOUT_SECS),
        tokio::net::lookup_host((name, 443)),
    )
    .await
    .ok()?
    .ok()?;

    let addrs: Vec<SocketAddr> = lookup.collect();
    addrs
        .iter()
        .find(|a| a.ip().is_ipv4())
        .or_else(|| addrs.first())
        .map(|a| a.ip())
}

/// Ask the stand-in's public host for `/get`; log, never fail, on a non-answer.
async fn probe_stand_in(resolve_from: &str) {
    let url = format!("https://{resolve_from}/get");
    let probe = timeout(
        Duration::from_secs(PROBE_TIMEOUT_SECS),
        reqwest::Client::new().get(&url).send(),
    )
    .await;
    match probe {
        Ok(Ok(response)) if response.status().is_success() => {
            info!("httpbin stand-in answers at {url}");
        }
        Ok(Ok(response)) => warn!("httpbin stand-in {url} answered {}", response.status()),
        Ok(Err(e)) => warn!("httpbin stand-in {url} is unreachable ({e})"),
        Err(_) => warn!(
            "httpbin stand-in {url} did not answer within {}s",
            PROBE_TIMEOUT_SECS
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_config_injects_nothing() {
        let cfg = HttpbinConfig {
            enabled: false,
            ..HttpbinConfig::default()
        };
        let rt = tokio::runtime::Runtime::new().unwrap();
        assert!(rt.block_on(resolve(&cfg)).is_none());
    }

    #[test]
    fn explicit_address_is_used_verbatim() {
        let cfg = HttpbinConfig {
            address: "172.17.0.1".to_string(),
            ..HttpbinConfig::default()
        };
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mapping = rt.block_on(resolve(&cfg)).expect("override resolves");
        assert_eq!(mapping.host, "httpbin.org");
        assert_eq!(mapping.address, "172.17.0.1");
        assert_eq!(mapping.add_host_arg(), "httpbin.org:172.17.0.1");
    }

    #[test]
    fn blank_host_injects_nothing() {
        let cfg = HttpbinConfig {
            host: "  ".to_string(),
            address: "172.17.0.1".to_string(),
            ..HttpbinConfig::default()
        };
        assert!(!cfg.is_active());
        let rt = tokio::runtime::Runtime::new().unwrap();
        assert!(rt.block_on(resolve(&cfg)).is_none());
    }
}
