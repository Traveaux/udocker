//! Stats /proc, events Docker, update resources, restart policies. Phase 4.
//!
//! Limites documentées : pas de cgroup par conteneur (CPU = somme utime+stime
//! de l'arbre, mémoire = somme RSS, réseau/blkio = 0, réseau partagé hôte).

use super::{db, not_found, reconcile, record_event, start_row, AppState};
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use std::collections::HashMap;
use std::sync::Arc;

// ---------------------------------------------------------------- stats

fn mem_total_bytes() -> u64 {
    std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|s| {
            s.lines().find_map(|l| {
                let mut it = l.split_whitespace();
                if it.next() == Some("MemTotal:") {
                    it.next()?.parse::<u64>().ok().map(|kb| kb * 1024)
                } else {
                    None
                }
            })
        })
        .unwrap_or(0)
}

fn ncpu() -> u64 {
    std::thread::available_parallelism()
        .map(|n| n.get() as u64)
        .unwrap_or(1)
}

/// Un échantillon stats au format attendu par Wings (audit Phase 0).
/// Unités Docker : CPU en nanosecondes (ticks × 1e7, HZ=100).
struct StatsSample<'a> {
    read: &'a str,
    preread: &'a str,
    cpu: u64,
    precpu: u64,
    sys: u64,
    presys: u64,
    mem: u64,
    procs: usize,
}

fn stats_json(s: &StatsSample<'_>) -> serde_json::Value {
    const TICK_NS: u64 = 10_000_000;
    serde_json::json!({
        "read": s.read,
        "preread": s.preread,
        "num_procs": s.procs,
        "cpu_stats": {
            "cpu_usage": {"total_usage": s.cpu * TICK_NS, "percpu_usage": []},
            "system_cpu_usage": s.sys * TICK_NS,
            "online_cpus": ncpu(),
        },
        "precpu_stats": {
            "cpu_usage": {"total_usage": s.precpu * TICK_NS, "percpu_usage": []},
            "system_cpu_usage": s.presys * TICK_NS,
            "online_cpus": ncpu(),
        },
        "memory_stats": {
            "usage": s.mem, "max_usage": s.mem, "limit": mem_total_bytes(),
            "stats": {"total_inactive_file": 0, "inactive_file": 0},
        },
        "networks": {},
        "network": {"rx_bytes": 0, "tx_bytes": 0},
    })
}

fn sample_for(pid: u32) -> (u64, u64, u64, usize) {
    let tree = super::lifecycle::process_tree(pid);
    let sample = super::lifecycle::TreeSample {
        cpu_ticks: tree.iter().map(|p| p.utime_ticks + p.stime_ticks).sum(),
        mem_bytes: tree
            .iter()
            .map(|p| p.rss_pages * super::lifecycle::page_size())
            .sum(),
        system_ticks: super::lifecycle::system_cpu_ticks(),
    };
    (
        sample.cpu_ticks,
        sample.system_ticks,
        sample.mem_bytes,
        tree.len(),
    )
}

fn take_sample(pid: u32, running: bool) -> (String, u64, u64, u64, usize) {
    if !running {
        return ("0001-01-01T00:00:00Z".to_string(), 0, 0, 0, 0usize);
    }
    let (c, s, m, n) = sample_for(pid);
    (super::lifecycle::now_rfc3339(), c, s, m, n)
}

pub(crate) async fn container_stats(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let conn = match db(&state) {
        Ok(c) => c,
        Err(e) => return e,
    };
    let row = match rudocker_state::resolve_container(&conn, &id) {
        Ok(Some(r)) => r,
        _ => return not_found("container", &id),
    };
    let (running, pid) = reconcile(&conn, &state.children, &row);
    let stream = q
        .get("stream")
        .map(|s| s == "1" || s == "true")
        .unwrap_or(true);
    let one_shot = q
        .get("one-shot")
        .map(|s| s == "1" || s == "true")
        .unwrap_or(false);
    // Premier échantillon : double mesure à 100 ms pour des deltas valides.
    // move : pid/running sont Copy, la closure reste 'static pour le spawn.
    let take = move || take_sample(pid, running);
    if !stream || one_shot {
        let (t1, c1, s1, _m1, n1) = take();
        std::thread::sleep(std::time::Duration::from_millis(100));
        let (t2, c2, s2, m2, n2) = take();
        return axum::Json(stats_json(&StatsSample {
            read: &t2,
            preread: &t1,
            cpu: c2,
            precpu: c1,
            sys: s2,
            presys: s1,
            mem: m2,
            procs: n2.max(n1),
        }))
        .into_response();
    }
    let row_id = row.id.clone();
    let state_clone = state.clone();
    let (tx, rx) = tokio::sync::mpsc::channel::<Vec<u8>>(16);
    tokio::spawn(async move {
        let mut prev = {
            let (t, c, s, _, _) = take();
            (t, c, s)
        };
        // Mémorise pour lisser entre requêtes.
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            let alive = rudocker_state::open(&state_clone.root)
                .ok()
                .and_then(|c| {
                    rudocker_state::resolve_container(&c, &row_id)
                        .ok()
                        .flatten()
                        .map(|r| {
                            super::reconcile(&c, &state_clone.children, &r).0
                                || r.status == "running"
                        })
                })
                .unwrap_or(false);
            let _ = alive;
            let (t, c, s, m, n) = take();
            let line = format!(
                "{}\n",
                serde_json::to_string(&stats_json(&StatsSample {
                    read: &t,
                    preread: &prev.0,
                    cpu: c,
                    precpu: prev.1,
                    sys: s,
                    presys: prev.2,
                    mem: m,
                    procs: n,
                }))
                .unwrap_or_default()
            );
            prev = (t, c, s);
            if tx.send(line.into_bytes()).await.is_err() {
                break;
            }
        }
    });
    let body_stream = tokio_stream::wrappers::ReceiverStream::new(rx).map(Ok::<_, std::io::Error>);
    Body::from_stream(body_stream).into_response()
}

// ---------------------------------------------------------------- events

fn parse_since(s: &str) -> Option<i64> {
    s.parse::<i64>().ok()
}

pub(crate) async fn events(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let since = q.get("since").and_then(|s| parse_since(s)).unwrap_or(0);
    let until = q.get("until").and_then(|s| parse_since(s));
    let filters: serde_json::Value = q
        .get("filters")
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(serde_json::Value::Null);
    // Listes possédées (déplacées dans le spawn).
    let type_filter: Option<Vec<String>> =
        filters.get("type").and_then(|v| v.as_array()).map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        });
    let event_filter: Option<Vec<String>> =
        filters.get("event").and_then(|v| v.as_array()).map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        });
    let matches = move |e: &super::models::EventRecord| {
        e.time >= since
            && until.map(|u| e.time <= u).unwrap_or(true)
            && type_filter
                .as_ref()
                .map(|a| a.iter().any(|x| x == &e.Type))
                .unwrap_or(true)
            && event_filter
                .as_ref()
                .map(|a| a.iter().any(|x| x == &e.Action))
                .unwrap_or(true)
    };
    let history: Vec<super::models::EventRecord> = state
        .events
        .lock()
        .map(|h| h.iter().filter(|e| matches(e)).cloned().collect())
        .unwrap_or_default();
    let mut rx = state.event_tx.subscribe();
    let (tx, out_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
    tokio::spawn(async move {
        for e in history {
            let line = format!("{}\n", serde_json::to_string(&e).unwrap_or_default());
            if tx.send(line.into_bytes()).await.is_err() {
                return;
            }
        }
        while let Ok(e) = rx.recv().await {
            if !matches(&e) {
                continue;
            }
            let line = format!("{}\n", serde_json::to_string(&e).unwrap_or_default());
            if tx.send(line.into_bytes()).await.is_err() {
                break;
            }
        }
    });
    let body_stream =
        tokio_stream::wrappers::ReceiverStream::new(out_rx).map(Ok::<_, std::io::Error>);
    Body::from_stream(body_stream).into_response()
}

// ---------------------------------------------------------------- update

pub(crate) async fn container_update(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: axum::Json<serde_json::Value>,
) -> Response {
    let conn = match db(&state) {
        Ok(c) => c,
        Err(e) => return e,
    };
    let row = match rudocker_state::resolve_container(&conn, &id) {
        Ok(Some(r)) => r,
        _ => return not_found("container", &id),
    };
    // Resources acceptées et stockées, sémantique soft documentée
    // (cgroups v2 réels seulement si délégués — Phase 6).
    let mut exec: super::models::ExecConfig =
        serde_json::from_str(&row.config_json).unwrap_or_default();
    if let Some(res) = body.get("Resources").or_else(|| body.get("resources")) {
        exec.resources = res.clone();
    } else {
        exec.resources = body.0.clone();
    }
    let json = serde_json::to_string(&exec).unwrap_or_else(|_| "{}".to_string());
    let _ = rudocker_state::set_container_config(&conn, &row.id, &json);
    axum::Json(serde_json::json!({"Warnings": []})).into_response()
}

// ---------------------------------------------------------------- restart monitor

fn policy_allows(policy: &str, code: i32, manual: bool, restarts: usize, max: u32) -> bool {
    if manual && (policy == "unless-stopped" || policy == "always") {
        // Arrêt explicite via API : pas de restart (sauf on-failed ci-dessous).
        if policy == "always" || policy == "unless-stopped" {
            return false;
        }
    }
    match policy {
        "always" => !manual,
        "unless-stopped" => !manual,
        "on-failed" | "on-failure" => {
            if code == 0 {
                return false;
            }
            if max > 0 && restarts as u32 >= max {
                return false;
            }
            true
        }
        _ => false, // "", "no", inconnu.
    }
}

/// Boucle du moniteur (toutes les 2 s) : reap, events die, restart selon politique.
/// NOTE Send : chaque connexion SQLite est ouverte/fermée dans un bloc synchrone,
/// jamais tenue à travers un await (rusqlite::Connection n'est pas Sync).
pub(crate) async fn restart_monitor(state: Arc<AppState>) {
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        // Snapshot des running (connexion courte).
        let running_rows: Vec<rudocker_state::ContainerRow> = rudocker_state::open(&state.root)
            .ok()
            .and_then(|c| rudocker_state::list_containers(&c).ok())
            .unwrap_or_default()
            .into_iter()
            .filter(|r| r.status == "running")
            .collect();
        // Détection synchrone des morts (reap + adoptés).
        let mut dead: Vec<(rudocker_state::ContainerRow, i32)> = Vec::new();
        for row in &running_rows {
            let code_opt = super::lifecycle::reap_if_exited(&state.children, &row.id);
            if let Some(code) = code_opt {
                dead.push((row.clone(), code));
                continue;
            }
            match row.pid {
                Some(pid) if super::lifecycle::is_alive(pid) => {}
                _ => dead.push((row.clone(), -1)),
            }
        }
        for (row, code) in &dead {
            if let Ok(conn) = rudocker_state::open(&state.root) {
                let _ = rudocker_state::set_exited(&conn, &row.id, *code);
            }
            record_event(
                &state,
                super::models::EventRecord::container("die", &row.id, &row.image_reference),
            );
            // Politique.
            let exec: super::models::ExecConfig =
                serde_json::from_str(&row.config_json).unwrap_or_default();
            let policy = if row.restart_policy.is_empty() {
                exec.restart_policy.clone()
            } else {
                row.restart_policy.clone()
            };
            let manual = state
                .manual_stops
                .lock()
                .map(|m| m.contains(&row.id))
                .unwrap_or(false);
            let count = state
                .restarts
                .lock()
                .map(|m| {
                    m.get(&row.id)
                        .map(|v| v.iter().filter(|t| t.elapsed().as_secs() < 60).count())
                        .unwrap_or(0)
                })
                .unwrap_or(0);
            if count >= 5 {
                tracing::warn!("{} : emballement restart (5/min), abandon", row.id);
                continue;
            }
            if !policy_allows(
                &policy.to_lowercase(),
                *code,
                manual,
                count,
                exec.restart_max,
            ) {
                continue;
            }
            tracing::info!("{} : restart (politique {policy}, exit {code})", row.id);
            if let Ok(mut m) = state.restarts.lock() {
                m.entry(row.id.clone())
                    .or_default()
                    .push(std::time::Instant::now());
            }
            // Repart de zéro (statut created) puis redémarre.
            let fresh: Option<rudocker_state::ContainerRow> =
                rudocker_state::open(&state.root).ok().and_then(|conn| {
                    let _ = conn.execute(
                        "UPDATE containers SET status='created' WHERE id=?1",
                        [&row.id],
                    );
                    rudocker_state::resolve_container(&conn, &row.id)
                        .ok()
                        .flatten()
                });
            if let Some(r2) = fresh {
                if r2.status == "running" {
                    continue; // redémarré entre-temps.
                }
                if let Err(e) = start_row(&state, &r2).await {
                    tracing::warn!("{} : restart échoué : {:?}", row.id, e);
                }
            }
        }
    }
}

/// Moniteur healthchecks (toutes les 5 s) : exécute Test dans le rootfs du
/// conteneur tournant (proot/bwrap) ou via `crun exec` (OCI), met à jour
/// le statut (starting → healthy | unhealthy après `retries` échecs).
/// StartPeriod : les échecs ne comptent pas (statut starting).
pub(crate) async fn health_monitor(state: Arc<AppState>) {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    let now_secs = || {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    };
    loop {
        tokio::time::sleep(Duration::from_secs(5)).await;
        let targets: Vec<(rudocker_state::ContainerRow, super::models::ExecConfig)> =
            rudocker_state::open(&state.root)
                .ok()
                .and_then(|c| rudocker_state::list_containers(&c).ok())
                .unwrap_or_default()
                .into_iter()
                .filter(|r| r.status == "running")
                .filter_map(|r| {
                    let exec: super::models::ExecConfig =
                        serde_json::from_str(&r.config_json).ok()?;
                    let hc = exec.healthcheck.clone()?;
                    if hc.disabled() {
                        return None;
                    }
                    Some((r, exec))
                })
                .collect();
        for (row, exec) in &targets {
            let hc = exec.healthcheck.clone().expect("filtré");
            let now = now_secs();
            // 1. Échéance (bloc synchrone, garde relâché avant l'await).
            let in_start_period = {
                let mut map = match state.health.lock() {
                    Ok(m) => m,
                    Err(_) => continue,
                };
                let entry =
                    map.entry(row.id.clone())
                        .or_insert_with(|| super::models::HealthState {
                            status: "starting".to_string(),
                            failing_streak: 0,
                            log: Default::default(),
                            next_due_secs: now,
                            started_secs: now,
                        });
                if now < entry.next_due_secs {
                    continue;
                }
                entry.next_due_secs = now + hc.interval().as_secs().max(1);
                now < entry.started_secs + hc.start_period().as_secs()
            };
            // 2. Test hors verrou.
            let (code, output) = run_health_test(&state, row, exec, &hc).await;
            let ts = now_secs() as i64;
            // 3. Mise à jour (bloc synchrone).
            {
                let mut map = match state.health.lock() {
                    Ok(m) => m,
                    Err(_) => continue,
                };
                let entry =
                    map.entry(row.id.clone())
                        .or_insert_with(|| super::models::HealthState {
                            status: "starting".to_string(),
                            failing_streak: 0,
                            log: Default::default(),
                            next_due_secs: now,
                            started_secs: now,
                        });
                entry.log.push_back(super::models::HealthLog {
                    Start: ts * 1_000_000_000,
                    End: now_secs() as i64 * 1_000_000_000,
                    ExitCode: code,
                    Output: output.chars().take(2048).collect(),
                });
                while entry.log.len() > 5 {
                    entry.log.pop_front();
                }
                if code == 0 {
                    entry.status = "healthy".to_string();
                    entry.failing_streak = 0;
                } else if in_start_period {
                    entry.status = "starting".to_string();
                } else {
                    entry.failing_streak += 1;
                    if entry.failing_streak >= hc.retries().max(1) {
                        entry.status = "unhealthy".to_string();
                    } else if entry.status != "unhealthy" {
                        entry.status = "starting".to_string();
                    }
                }
            }
        }
    }
}

/// Exécute un test healthcheck, retourne (exit, sortie tronquée).
async fn run_health_test(
    state: &AppState,
    row: &rudocker_state::ContainerRow,
    exec: &super::models::ExecConfig,
    hc: &rudocker_core::image_config::HealthcheckCfg,
) -> (i32, String) {
    let argv: Vec<String> = match hc.Test.first().map(String::as_str) {
        Some("CMD-SHELL") => vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            hc.Test.get(1).cloned().unwrap_or_default(),
        ],
        Some("CMD") => hc.Test[1..].to_vec(),
        _ => return (1, "test healthcheck inconnu".to_string()),
    };
    if argv.is_empty() {
        return (1, "test vide".to_string());
    }
    let timeout = hc.timeout().max(std::time::Duration::from_secs(1));
    if super::is_oci_backend(&row.backend) {
        let Some(bin) = rudocker_runtime::oci::find_named(&row.backend) else {
            return (1, "runtime OCI introuvable".to_string());
        };
        let mut args = vec!["exec".to_string(), row.id.clone()];
        args.extend(argv);
        return run_captured(&bin.to_string_lossy(), &args, timeout).await;
    }
    // proot/bwrap/direct/natif : argv backend + capture.
    let backend = match super::backend_for_row(state, row) {
        Ok(b) if !super::is_oci_backend(&b) => b,
        _ => return (1, "backend indisponible".to_string()),
    };
    let spec = super::spawn_spec_for(state, row, exec, backend);
    let argv = match super::lifecycle::build_backend_argv(&state.root, &spec) {
        Ok(a) => a,
        Err(e) => return (1, e),
    };
    run_captured(&argv[0], &argv[1..], timeout).await
}

async fn run_captured(prog: &str, args: &[String], timeout: std::time::Duration) -> (i32, String) {
    let mut cmd = tokio::process::Command::new(prog);
    cmd.args(args);
    cmd.stdin(std::process::Stdio::null());
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    cmd.kill_on_drop(true);
    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return (1, e.to_string()),
    };
    let pid = child.id();
    // wait_with_output consomme le handle : on l'isole dans une tâche pour
    // pouvoir tuer par PID en cas de timeout (pas de zombie : la tâche récolte).
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let _ = tx.send(child.wait_with_output().await);
    });
    match tokio::time::timeout(timeout, rx).await {
        Ok(Ok(Ok(o))) => {
            let mut text = String::from_utf8_lossy(&o.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&o.stderr));
            (
                o.status.code().unwrap_or(128),
                text.chars().take(2048).collect(),
            )
        }
        _ => {
            if let Some(pid) = pid {
                let _ = nix::sys::signal::kill(
                    nix::unistd::Pid::from_raw(pid as i32),
                    nix::sys::signal::Signal::SIGKILL,
                );
            }
            (1, "timeout healthcheck".to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::policy_allows;

    #[test]
    fn policies() {
        assert!(policy_allows("always", 0, false, 0, 0));
        assert!(!policy_allows("always", 0, true, 0, 0));
        assert!(policy_allows("unless-stopped", 0, false, 0, 0));
        assert!(!policy_allows("unless-stopped", 1, true, 0, 0));
        assert!(policy_allows("on-failed", 1, false, 0, 0));
        assert!(!policy_allows("on-failed", 0, false, 0, 0));
        assert!(!policy_allows("on-failed", 1, false, 3, 3));
        assert!(!policy_allows("no", 1, false, 0, 0));
        assert!(!policy_allows("", 1, false, 0, 0));
    }
}
