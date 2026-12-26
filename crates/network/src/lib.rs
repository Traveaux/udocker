//! rudocker-network : Phase 1 squelette (parsing ports, réseaux logiques).
//! Proxy userspace TCP/UDP + slirp4netns/pasta : Phase 6.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::net::{TcpListener, TcpStream, UdpSocket};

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

/// Port publié Docker (`PortBindings` : `"80/tcp": [{"HostPort":"8080"}]`).
/// `host_port == container_port` : le processus invité (réseau partagé) bind
/// directement le port ; sinon un proxy userspace relaie hôte → 127.0.0.1.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishedPort {
    pub host_port: u16,
    pub container_port: u16,
    pub proto: String,
}

impl PublishedPort {
    pub fn needs_proxy(&self) -> bool {
        self.host_port != self.container_port
    }
}

/// Extrait les ports publiés (hôte + conteneur + proto) depuis PortBindings.
pub fn published_ports_from_bindings(v: &serde_json::Value) -> Vec<PublishedPort> {
    let mut out = Vec::new();
    let Some(map) = v.as_object() else {
        return out;
    };
    for (spec, bindings) in map {
        let (port_s, proto) = match spec.split_once('/') {
            Some((p, pr)) => (p, pr.to_lowercase()),
            None => (spec.as_str(), "tcp".to_string()),
        };
        if proto != "tcp" && proto != "udp" {
            continue;
        }
        let Ok(container_port) = port_s.parse::<u16>() else {
            continue;
        };
        if container_port == 0 {
            continue;
        }
        let Some(arr) = bindings.as_array() else {
            continue;
        };
        for b in arr {
            let Some(hp) = b.get("HostPort").and_then(|p| p.as_str()) else {
                continue;
            };
            let Ok(host_port) = hp.trim().parse::<u16>() else {
                continue;
            };
            if host_port == 0 {
                continue;
            }
            out.push(PublishedPort {
                host_port,
                container_port,
                proto: proto.clone(),
            });
        }
    }
    out.sort_by(|a, b| {
        (a.host_port, a.container_port, &a.proto).cmp(&(b.host_port, b.container_port, &b.proto))
    });
    out.dedup();
    out
}

/// Teste si un port UDP hôte est libre.
pub fn udp_v4_free(port: u16) -> bool {
    std::net::UdpSocket::bind(("0.0.0.0", port)).is_ok()
}

#[derive(Debug, Error)]
pub enum ProxyError {
    #[error("bind {proto} 0.0.0.0:{port} : {err}")]
    Bind {
        proto: String,
        port: u16,
        err: String,
    },
    #[error("proto inconnu '{0}' (tcp|udp)")]
    BadProto(String),
}

enum BoundInner {
    Tcp(TcpListener),
    Udp(Arc<UdpSocket>),
}

/// Proxy lié mais pas encore lancé (les ports sont réservés avant le spawn
/// du conteneur : échec propre sans processus orphelin).
pub struct BoundProxy {
    pub mapping: PublishedPort,
    inner: BoundInner,
}

impl BoundProxy {
    pub fn local_port(&self) -> Option<u16> {
        match &self.inner {
            BoundInner::Tcp(l) => l.local_addr().ok().map(|a| a.port()),
            BoundInner::Udp(u) => u.local_addr().ok().map(|a| a.port()),
        }
    }
}

/// Réserve le port hôte (0.0.0.0) pour un port publié.
pub async fn bind_proxy(m: &PublishedPort) -> Result<BoundProxy, ProxyError> {
    let addr = SocketAddr::from(([0, 0, 0, 0], m.host_port));
    match m.proto.as_str() {
        "tcp" => TcpListener::bind(addr)
            .await
            .map(|l| BoundProxy {
                mapping: m.clone(),
                inner: BoundInner::Tcp(l),
            })
            .map_err(|e| ProxyError::Bind {
                proto: "tcp".into(),
                port: m.host_port,
                err: e.to_string(),
            }),
        "udp" => UdpSocket::bind(addr)
            .await
            .map(|u| BoundProxy {
                mapping: m.clone(),
                inner: BoundInner::Udp(Arc::new(u)),
            })
            .map_err(|e| ProxyError::Bind {
                proto: "udp".into(),
                port: m.host_port,
                err: e.to_string(),
            }),
        other => Err(ProxyError::BadProto(other.to_string())),
    }
}

fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        // /proc absent (hors Linux) : on ne coupe pas le proxy tout seul.
        return cfg!(not(target_os = "linux"));
    };
    !stat
        .rfind(')')
        .and_then(|p| stat[p + 1..].split_whitespace().next())
        .is_some_and(|s| s == "Z")
}

/// Exécute un proxy autonome jusqu'à la mort du processus conteneur `pid`
/// (utilisé comme helper `rudocker __net-proxy` pour les chemins CLI locaux
/// où le processus parent quitte juste après le lancement du conteneur).
pub async fn run_proxy_process(
    host_port: u16,
    container_port: u16,
    proto: &str,
    pid: u32,
) -> Result<(), ProxyError> {
    let mapping = PublishedPort {
        host_port,
        container_port,
        proto: proto.to_string(),
    };
    let bound = bind_proxy(&mapping).await?;
    spawn_bound_proxy(bound, pid).await.ok();
    Ok(())
}

/// Lance le relais vers `127.0.0.1:<container_port>` et s'arrête quand le
/// processus conteneur `pid` meurt (ou quand la tâche est annulée).
pub fn spawn_bound_proxy(bound: BoundProxy, pid: u32) -> tokio::task::JoinHandle<()> {
    let m = bound.mapping;
    let target = SocketAddr::from(([127, 0, 0, 1], m.container_port));
    match bound.inner {
        BoundInner::Tcp(listener) => tokio::spawn(async move {
            run_tcp(listener, target, pid).await;
        }),
        BoundInner::Udp(sock) => tokio::spawn(async move {
            run_udp(sock, target, pid).await;
        }),
    }
}

async fn run_tcp(listener: TcpListener, target: SocketAddr, pid: u32) {
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = tick.tick() => {
                if !pid_alive(pid) {
                    break;
                }
            }
            res = listener.accept() => {
                match res {
                    Ok((mut inbound, _)) => {
                        tokio::spawn(async move {
                            let connect = tokio::time::timeout(
                                Duration::from_secs(5),
                                TcpStream::connect(target),
                            )
                            .await;
                            if let Ok(Ok(mut outbound)) = connect {
                                let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound)
                                    .await;
                            }
                        });
                    }
                    Err(_) => {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        }
    }
}

enum UdpEvent {
    Reply(Vec<u8>, SocketAddr),
    Expire(SocketAddr),
}

async fn run_udp(sock: Arc<UdpSocket>, target: SocketAddr, pid: u32) {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<UdpEvent>(128);
    let mut clients: HashMap<SocketAddr, (Arc<UdpSocket>, Instant)> = HashMap::new();
    let mut buf = vec![0u8; 65535];
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut ticks: u32 = 0;
    loop {
        tokio::select! {
            _ = tick.tick() => {
                if !pid_alive(pid) {
                    break;
                }
                ticks = ticks.wrapping_add(1);
                if ticks.is_multiple_of(24) {
                    let now = Instant::now();
                    clients.retain(|_, (_, last)| {
                        now.duration_since(*last) < Duration::from_secs(120)
                    });
                }
            }
            res = sock.recv_from(&mut buf) => {
                if let Ok((n, src)) = res {
                    let upstream = match clients.get_mut(&src) {
                        Some((up, last)) => {
                            *last = Instant::now();
                            up.clone()
                        }
                        None => {
                            let Ok(up) = UdpSocket::bind("0.0.0.0:0").await else {
                                continue;
                            };
                            let up = Arc::new(up);
                            clients.insert(src, (up.clone(), Instant::now()));
                            let up_reader = up.clone();
                            let tx_reader = tx.clone();
                            tokio::spawn(async move {
                                let mut rbuf = vec![0u8; 65535];
                                loop {
                                    match tokio::time::timeout(
                                        Duration::from_secs(300),
                                        up_reader.recv_from(&mut rbuf),
                                    )
                                    .await
                                    {
                                        Ok(Ok((rn, _))) => {
                                            if tx_reader
                                                .send(UdpEvent::Reply(
                                                    rbuf[..rn].to_vec(),
                                                    src,
                                                ))
                                                .await
                                                .is_err()
                                            {
                                                break;
                                            }
                                        }
                                        _ => {
                                            let _ = tx_reader.send(UdpEvent::Expire(src)).await;
                                            break;
                                        }
                                    }
                                }
                            });
                            up
                        }
                    };
                    let _ = upstream.send_to(&buf[..n], target).await;
                }
            }
            ev = rx.recv() => {
                match ev {
                    Some(UdpEvent::Reply(data, client)) => {
                        let _ = sock.send_to(&data, client).await;
                    }
                    Some(UdpEvent::Expire(client)) => {
                        clients.remove(&client);
                    }
                    None => break,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn bindings_ports_parsed() {
        let v: serde_json::Value =
            serde_json::json!({"8099/tcp": [{"HostIp": "0.0.0.0", "HostPort": "8099"}]});
        assert_eq!(host_ports_from_bindings(&v), vec![8099]);
    }

    #[test]
    fn published_ports_parse_host_et_conteneur() {
        let v: serde_json::Value = serde_json::json!({
            "8080/tcp": [{"HostIp": "0.0.0.0", "HostPort": "18080"}],
            "53/udp": [{"HostPort": "15353"}],
            "9000/tcp": [{"HostPort": ""}],
        });
        let out = published_ports_from_bindings(&v);
        assert_eq!(
            out,
            vec![
                PublishedPort {
                    host_port: 15353,
                    container_port: 53,
                    proto: "udp".into()
                },
                PublishedPort {
                    host_port: 18080,
                    container_port: 8080,
                    proto: "tcp".into()
                },
            ]
        );
        assert!(out[0].needs_proxy());
    }

    #[test]
    fn published_ports_meme_port_sans_proxy() {
        let v: serde_json::Value = serde_json::json!({"25565/tcp": [{"HostPort": "25565"}]});
        let out = published_ports_from_bindings(&v);
        assert_eq!(out.len(), 1);
        assert!(!out[0].needs_proxy());
    }

    fn free_tcp_port() -> u16 {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    }

    #[tokio::test]
    async fn proxy_tcp_relaie_vers_le_conteneur() {
        // Serveur "conteneur" local qui renvoie chaque ligne en majuscules.
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_port = upstream.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut sock, _) = upstream.accept().await.unwrap();
            let mut buf = [0u8; 16];
            let n = sock.read(&mut buf).await.unwrap();
            let upper = buf[..n].to_ascii_uppercase();
            sock.write_all(&upper).await.unwrap();
        });
        let proxy_port = free_tcp_port();
        let m = PublishedPort {
            host_port: proxy_port,
            container_port: up_port,
            proto: "tcp".into(),
        };
        let bound = bind_proxy(&m).await.unwrap();
        let handle = spawn_bound_proxy(bound, std::process::id());
        let mut client = TcpStream::connect(("127.0.0.1", proxy_port)).await.unwrap();
        client.write_all(b"ping").await.unwrap();
        let mut resp = [0u8; 4];
        client.read_exact(&mut resp).await.unwrap();
        assert_eq!(&resp, b"PING");
        handle.abort();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn proxy_udp_relaie_vers_le_conteneur() {
        let upstream = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let up_port = upstream.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let mut buf = [0u8; 16];
            let (n, src) = upstream.recv_from(&mut buf).await.unwrap();
            let upper = buf[..n].to_ascii_uppercase();
            upstream.send_to(&upper, src).await.unwrap();
        });
        let proxy_port = free_tcp_port();
        let m = PublishedPort {
            host_port: proxy_port,
            container_port: up_port,
            proto: "udp".into(),
        };
        let bound = bind_proxy(&m).await.unwrap();
        let handle = spawn_bound_proxy(bound, std::process::id());
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        client
            .send_to(b"pong", ("127.0.0.1", proxy_port))
            .await
            .unwrap();
        let mut buf = [0u8; 4];
        let (n, _) = tokio::time::timeout(Duration::from_secs(2), client.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&buf[..n], b"PONG");
        handle.abort();
        server.await.unwrap();
    }
}
