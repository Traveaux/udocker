//! rudocker-network : Phase 1 squelette (parsing ports, réseaux logiques).
//! Proxy userspace TCP/UDP + slirp4netns/pasta : Phase 6.

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum NetworkError {
    #[error("port invalide '{0}': {1}")]
    BadPort(String, String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PortMapping {
    pub host_port: u16,
    pub container_port: u16,
    pub proto: String,
}

/// Parse `-p host:container[/tcp|/udp]` minimal (Phase 1).
pub fn parse_port_mapping(s: &str) -> Result<PortMapping, NetworkError> {
    let (ports, proto) = match s.split_once('/') {
        Some((p, pr)) => (p, pr.to_string()),
        None => (s, "tcp".to_string()),
    };
    if proto != "tcp" && proto != "udp" {
        return Err(NetworkError::BadPort(s.into(), "proto tcp|udp".into()));
    }
    let (h, c) = ports
        .split_once(':')
        .ok_or_else(|| NetworkError::BadPort(s.into(), "format host:container".into()))?;
    let host_port: u16 = h
        .parse()
        .map_err(|_| NetworkError::BadPort(s.into(), "host_port 1-65535".into()))?;
    let container_port: u16 = c
        .parse()
        .map_err(|_| NetworkError::BadPort(s.into(), "container_port 1-65535".into()))?;
    if host_port < 1024 {
        // Contrainte rootless documentée : on refuse explicitement, pas de bind silencieux.
        return Err(NetworkError::BadPort(
            s.into(),
            "ports <1024 indisponibles en rootless".into(),
        ));
    }
    Ok(PortMapping {
        host_port,
        container_port,
        proto,
    })
}

/// Teste si un port TCP hôte est libre (bind 0.0.0.0:port puis relâche).
/// Réseau partagé avec l'hôte (tous backends Phase 6) : évite les collisions
/// silencieuses. TOCTOU connu : re-vérifié au mieux, documenté.
pub fn tcp_v4_free(port: u16) -> bool {
    std::net::TcpListener::bind(("0.0.0.0", port)).is_ok()
}

/// Extrait les ports hôtes depuis PortBindings Docker
/// ({"80/tcp": [{"HostPort": "8080"}]}).
pub fn host_ports_from_bindings(v: &serde_json::Value) -> Vec<u16> {
    let mut out = Vec::new();
    if let Some(map) = v.as_object() {
        for bindings in map.values() {
            if let Some(arr) = bindings.as_array() {
                for b in arr {
                    if let Some(p) = b.get("HostPort").and_then(|p| p.as_str()) {
                        if let Ok(n) = p.parse::<u16>() {
                            if n > 0 {
                                out.push(n);
                            }
                        }
                    }
                }
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bindings_ports_parsed() {
        let v: serde_json::Value =
            serde_json::json!({"8099/tcp": [{"HostIp": "0.0.0.0", "HostPort": "8099"}]});
        assert_eq!(host_ports_from_bindings(&v), vec![8099]);
    }
}
