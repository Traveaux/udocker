//! Clients HTTP : résolveur DNS de secours pour Termux/Android.
//!
//! Un binaire statique musl n'utilise pas le résolveur de bionic : musl lit
//! `/etc/resolv.conf`, absent sur Android. Sur Termux, on construit donc un
//! résolveur hickory à partir de `$PREFIX/etc/resolv.conf` (ou de serveurs
//! publics en dernier recours), puis on l'injecte dans reqwest.
//! Ailleurs, le résolveur système reste utilisé (pas de changement).

use hickory_resolver::config::{LookupIpStrategy, NameServerConfigGroup, ResolverConfig};
use hickory_resolver::name_server::TokioConnectionProvider;
use hickory_resolver::Resolver;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

const FALLBACK_DNS: &[&str] = &["8.8.8.8", "1.1.1.1"];

/// Vrai sur Termux/Android (binaire musl hors bionic).
pub fn is_termux() -> bool {
    std::env::var_os("TERMUX_VERSION").is_some()
        || std::env::var_os("PREFIX")
            .map(|p| p.to_string_lossy().contains("com.termux"))
            .unwrap_or(false)
        || std::env::var_os("HOME")
            .map(|p| p.to_string_lossy().contains("/com.termux/"))
            .unwrap_or(false)
}

fn resolv_conf_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(prefix) = std::env::var_os("PREFIX") {
        out.push(PathBuf::from(prefix).join("etc/resolv.conf"));
    }
    out.push(PathBuf::from(
        "/data/data/com.termux/files/usr/etc/resolv.conf",
    ));
    out.push(PathBuf::from("/etc/resolv.conf"));
    out
}

fn parse_nameservers(text: &str) -> Vec<IpAddr> {
    text.lines()
        .filter_map(|line| {
            let rest = line.trim().strip_prefix("nameserver")?.trim();
            rest.split_whitespace().next()?.parse::<IpAddr>().ok()
        })
        .collect()
}

fn nameservers() -> Vec<IpAddr> {
    for path in resolv_conf_candidates() {
        if let Ok(text) = std::fs::read_to_string(&path) {
            let ips = parse_nameservers(&text);
            if !ips.is_empty() {
                return ips;
            }
        }
    }
    FALLBACK_DNS
        .iter()
        .filter_map(|s| s.parse::<IpAddr>().ok())
        .collect()
}

#[derive(Clone)]
struct HickoryFallback {
    inner: Resolver<TokioConnectionProvider>,
}

impl Resolve for HickoryFallback {
    fn resolve(&self, name: Name) -> Resolving {
        let inner = self.inner.clone();
        let host = name.as_str().to_string();
        Box::pin(async move {
            let lookup = inner
                .lookup_ip(host.as_str())
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;
            let addrs: Vec<SocketAddr> = lookup.iter().map(|ip| SocketAddr::new(ip, 0)).collect();
            let addrs: Addrs = Box::new(addrs.into_iter());
            Ok(addrs)
        })
    }
}

/// Builder reqwest commun. Sur Termux, force le résolveur hickory local.
pub fn client_builder() -> reqwest::ClientBuilder {
    let builder = reqwest::Client::builder().user_agent("rudocker/0.1.0");
    if !is_termux() {
        return builder;
    }
    let ips = nameservers();
    let group = NameServerConfigGroup::from_ips_clear(&ips, 53, true);
    let config = ResolverConfig::from_parts(None, Vec::new(), group);
    let mut rb = Resolver::builder_with_config(config, TokioConnectionProvider::default());
    rb.options_mut().ip_strategy = LookupIpStrategy::Ipv4AndIpv6;
    let resolver = rb.build();
    builder.dns_resolver(Arc::new(HickoryFallback { inner: resolver }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_resolv_conf() {
        let ips = parse_nameservers("nameserver 8.8.8.8\nnameserver 2001:4860:4860::8888\n");
        assert_eq!(ips.len(), 2);
        assert_eq!(ips[0].to_string(), "8.8.8.8");
    }

    #[test]
    fn fallback_ips_are_valid() {
        assert_eq!(FALLBACK_DNS.len(), 2);
        for ip in FALLBACK_DNS {
            assert!(ip.parse::<IpAddr>().is_ok());
        }
    }
}
