//! rudocker-daemon : HTTP Docker Engine (subset Wings) sur socket Unix.
//! Écoute : `<root>/docker.sock`. Négociation API 1.44 (Wings latest).
//! Lifecycle Phase 3 : process détachés + logs fichier + signaux.
//! Formats contraints par references/upstream-wings/environment/docker/*.go.

mod console;
pub mod lifecycle;
pub mod models;
mod ops;

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use futures_util::StreamExt;
use lifecycle::ChildMap;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// Version d'API annoncée (négociation FromEnv côté Wings).
pub const API_VERSION: &str = "1.44";

pub fn socket_path(root: &std::path::Path) -> PathBuf {
    root.join("docker.sock")
}

#[derive(Clone)]
pub(crate) struct AppState {
    root: PathBuf,
    children: ChildMap,
    networks: Arc<Mutex<HashSet<String>>>,
    /// Writers fifo stdin par conteneur (tenus ouverts en O_RDWR).
    stdin_handles: Arc<Mutex<HashMap<String, std::fs::File>>>,
    /// Execs créés (perdus au redémarrage, documenté).
    execs: Arc<Mutex<HashMap<String, models::ExecRecord>>>,
    /// Handles des execs spawnés par cette instance.
    exec_children: Arc<Mutex<HashMap<String, tokio::process::Child>>>,
    /// Historique d'événements (anneau, 1000 max) + diffusion live.
    events: Arc<Mutex<std::collections::VecDeque<models::EventRecord>>>,
    event_tx: tokio::sync::broadcast::Sender<models::EventRecord>,
    /// Ids arrêtés explicitement (stop/kill/remove) pour unless-stopped.
    manual_stops: Arc<Mutex<HashSet<String>>>,
    /// Horodatages des restarts (garde-fou emballement).
    restarts: Arc<Mutex<HashMap<String, Vec<std::time::Instant>>>>,
    /// Santé healthcheck par conteneur (Phase 7).
    health: Arc<Mutex<HashMap<String, models::HealthState>>>,
    /// Tâches proxy des ports publiés (hôte ≠ conteneur), annulées à l'arrêt.
    proxies: Arc<Mutex<HashMap<String, Vec<tokio::task::AbortHandle>>>>,
}

/// Enregistre un événement (historique + live, best-effort).
pub(crate) fn record_event(state: &AppState, ev: models::EventRecord) {
    if let Ok(mut hist) = state.events.lock() {
        hist.push_back(ev.clone());
        while hist.len() > 1000 {
            hist.pop_front();
        }
    }
    let _ = state.event_tx.send(ev);
}

fn err(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(serde_json::json!({"message": msg.into()}))).into_response()
}

fn not_found(kind: &str, id: &str) -> Response {
    err(StatusCode::NOT_FOUND, format!("No such {kind}: {id}"))
}

/// Retire `/v1.44` (M.m) en tête de chemin, ou None.
fn strip_version_prefix(path: &str) -> Option<&str> {
    if !path.starts_with("/v") {
        return None;
    }
    let after_v = &path[2..];
    let end = after_v.find('/')?;
    let ver = &after_v[..end];
    let (maj, min) = ver.split_once('.')?;
    if maj.chars().all(|c| c.is_ascii_digit())
        && !maj.is_empty()
        && min.chars().all(|c| c.is_ascii_digit())
        && !min.is_empty()
    {
        Some(&after_v[end..])
    } else {
        None
    }
}
/// Ouvre la base (une connexion par requête : rusqlite n'est pas Sync).
/// allow(result_large_err) : les handlers axum retournent Response de toute façon.
#[allow(clippy::result_large_err)]
pub(crate) fn db(state: &AppState) -> Result<rusqlite::Connection, Response> {
    rudocker_state::open(&state.root)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, format!("sqlite: {e}")))
}

/// Réconcilie l'état : (running, pid). Met à jour la base si mort constatée.
pub(crate) fn reconcile(
    conn: &rusqlite::Connection,
    children: &ChildMap,
    row: &rudocker_state::ContainerRow,
) -> (bool, u32) {
    if row.status != "running" {
        return (false, 0);
    }
    if let Some(code) = lifecycle::reap_if_exited(children, &row.id) {
        let _ = rudocker_state::set_exited(conn, &row.id, code);
        return (false, 0);
    }
    if let Some(pid) = row.pid {
        if lifecycle::is_alive(pid) {
            return (true, pid);
        }
        // Mort sans handle (ancien démon) : code inconnu.
        let _ = rudocker_state::set_exited(conn, &row.id, -1);
        return (false, 0);
    }
    let _ = rudocker_state::set_exited(conn, &row.id, -1);
    (false, 0)
}

pub(crate) fn load_exec(row: &rudocker_state::ContainerRow) -> models::ExecConfig {
    serde_json::from_str(&row.config_json).unwrap_or_default()
}

/// Backend effectif côté démon : palier le plus haut disponible (miroir CLI).
#[allow(clippy::result_large_err)]
pub(crate) fn pick_backend(root: &std::path::Path) -> Result<String, Response> {
    rudocker_runtime::tier::resolve(root, "auto")
        .map(|(_, kind)| kind.to_string())
        .map_err(|e| err(StatusCode::SERVICE_UNAVAILABLE, e))
}

/// Famille OCI ?
pub(crate) fn is_oci_backend(backend: &str) -> bool {
    matches!(backend, "crun" | "runc" | "youki")
}

// ---------------------------------------------------------------- ping/version/info

async fn ping() -> &'static str {
    "OK"
}

async fn version() -> Json<serde_json::Value> {
    let kernel = std::fs::read_to_string("/proc/version")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    Json(serde_json::json!({
        "Platform": {"Name": "rudocker"},
        "Components": [{"Name": "rudocker", "Version": env!("CARGO_PKG_VERSION"),
            "Details": {"ApiVersion": API_VERSION}}],
        "Version": env!("CARGO_PKG_VERSION"),
        "ApiVersion": API_VERSION,
        "MinAPIVersion": "1.24",
        "GitCommit": "",
        "Os": "linux",
        "Arch": std::env::consts::ARCH,
        "KernelVersion": kernel,
        "Experimental": false,
        "BuildTime": "",
    }))
}

fn mem_total_kb() -> u64 {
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

async fn info(State(state): State<Arc<AppState>>) -> Response {
    let conn = match db(&state) {
        Ok(c) => c,
        Err(e) => return e,
    };
    let containers = rudocker_state::list_containers(&conn).unwrap_or_default();
    let mut running = 0;
    for row in &containers {
        let (r, _) = reconcile(&conn, &state.children, row);
        if r {
            running += 1;
        }
    }
    let images = rudocker_core::store::Store::new(state.root.clone())
        .list_images()
        .map(|l| l.len())
        .unwrap_or(0);
    let kernel = std::fs::read_to_string("/proc/version")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let ncpu = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    Json(serde_json::json!({
        "ID": "rudocker",
        "Containers": containers.len(),
        "ContainersRunning": running,
        "ContainersPaused": 0,
        "ContainersStopped": containers.len().saturating_sub(running),
        "Images": images,
        "ServerVersion": env!("CARGO_PKG_VERSION"),
        "Architecture": std::env::consts::ARCH,
        "OperatingSystem": "rudocker",
        "KernelVersion": kernel,
        "MemTotal": mem_total_kb(),
        "NCPU": ncpu,
    }))
    .into_response()
}

// ---------------------------------------------------------------- images

async fn images_list(State(state): State<Arc<AppState>>) -> Response {
    let store = rudocker_core::store::Store::new(state.root.clone());
    let list = match store.list_images() {
        Ok(l) => l,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let out: Vec<serde_json::Value> = list
        .iter()
        .map(|s| {
            serde_json::json!({
                "Id": s.meta.config_digest,
                "RepoTags": [s.meta.reference],
                "RepoDigests": s.meta.manifest_digest.clone().map(|d| vec![format!("{}@{}", s.meta.reference.split_once(':').map(|(r, _)| r).unwrap_or(&s.meta.reference), d)]).unwrap_or_default(),
                "Created": 0,
                "Size": 0,
                "Labels": {},
            })
        })
        .collect();
    Json(out).into_response()
}

async fn images_create(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let from = q.get("fromImage").cloned().unwrap_or_default();
    if from.is_empty() {
        return err(StatusCode::BAD_REQUEST, "fromImage requis");
    }
    // fromImage peut déjà contenir :tag ; ?tag= ne sert que si absent.
    let reference = if from.contains(':') || from.contains('@') {
        from.clone()
    } else {
        let tag = q
            .get("tag")
            .cloned()
            .unwrap_or_else(|| "latest".to_string());
        format!("{from}:{tag}")
    };
    let img = match rudocker_core::reference::ImageRef::parse(&reference) {
        Ok(r) => r,
        Err(e) => return err(StatusCode::BAD_REQUEST, e.to_string()),
    };
    let plat = rudocker_core::reference::Platform::default();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let root = state.root.clone();
    tokio::spawn(async move {
        let send = |v: serde_json::Value| {
            let line = format!("{}\r\n", serde_json::to_string(&v).unwrap_or_default());
            let _ = tx.send(line);
        };
        send(serde_json::json!({"status": format!("Pulling from {}", img.repository)}));
        let res = rudocker_core::pull::pull(&img, &plat, &root, |ev| {
            use rudocker_core::registry::ProgressEvent as E;
            match ev {
                E::BlobStart { digest, size } => send(serde_json::json!({
                    "status": "Pulling fs layer",
                    "progressDetail": {"current": 0, "total": size.unwrap_or(0)},
                    "id": digest,
                })),
                E::BlobChunk {
                    digest,
                    downloaded,
                    total,
                } => send(serde_json::json!({
                    "status": "Downloading",
                    "progressDetail": {"current": downloaded, "total": total.unwrap_or(0)},
                    "id": digest,
                })),
                E::BlobDone { digest, .. } => send(serde_json::json!({
                    "status": "Download complete",
                    "progressDetail": {},
                    "id": digest,
                })),
                E::Status(s) => send(serde_json::json!({"status": s})),
            }
        })
        .await;
        match res {
            Ok(pulled) => {
                // Index SQLite (best-effort).
                if let Ok(conn) = rudocker_state::open(&root) {
                    let layers = serde_json::to_string(&pulled.meta.layers).unwrap_or_default();
                    let _ = rudocker_state::upsert_image(
                        &conn,
                        rudocker_state::ImageRecord {
                            reference: &pulled.meta.reference,
                            registry: &pulled.meta.registry,
                            repository: &pulled.meta.repository,
                            tag: &pulled.meta.tag,
                            manifest_digest: pulled.meta.manifest_digest.as_deref(),
                            config_digest: &pulled.meta.config_digest,
                            layers_json: &layers,
                            os: &pulled.meta.platform_os,
                            arch: &pulled.meta.platform_arch,
                        },
                    );
                }
                send(
                    serde_json::json!({"status": format!("Status: Downloaded newer image for {}", pulled.meta.reference)}),
                );
            }
            Err(e) => send(serde_json::json!({"error": e.to_string()})),
        }
    });
    let stream = tokio_stream::wrappers::UnboundedReceiverStream::new(rx)
        .map(|s: String| Ok::<_, std::io::Error>(s.into_bytes()));
    // Docker renvoie 200 même en cas d'erreur (objet {"error"} dans le flux).
    Body::from_stream(stream).into_response()
}

// ---------------------------------------------------------------- containers

async fn containers_list(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let conn = match db(&state) {
        Ok(c) => c,
        Err(e) => return e,
    };
    // Filtres Docker : all, limit, filters={"status":[],"label":[],"name":[]}.
    let show_all = q
        .get("all")
        .map(|s| s == "1" || s == "true")
        .unwrap_or(false);
    let limit: Option<usize> = q.get("limit").and_then(|s| s.parse().ok());
    let filters: serde_json::Value = q
        .get("filters")
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(serde_json::Value::Null);
    let str_list = |key: &str| -> Option<Vec<String>> {
        filters.get(key).and_then(|v| v.as_array()).map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
    };
    let status_f = str_list("status");
    let label_f = str_list("label");
    let name_f = str_list("name");
    let list = rudocker_state::list_containers(&conn).unwrap_or_default();
    let mut out = Vec::new();
    for row in &list {
        let (running, _) = reconcile(&conn, &state.children, row);
        let st = if running {
            "running"
        } else {
            row.status.as_str()
        };
        // Docker : défaut = running seuls, `all=1` = tout.
        if !show_all && st != "running" {
            continue;
        }
        if let Some(ref want) = status_f {
            if !want.iter().any(|w| w == st) {
                continue;
            }
        }
        let exec: models::ExecConfig = serde_json::from_str(&row.config_json).unwrap_or_default();
        if let Some(ref want) = label_f {
            let has = want.iter().all(|w| match w.split_once('=') {
                Some((k, v)) => exec.labels.get(k).map(|x| x == v).unwrap_or(false),
                None => exec.labels.contains_key(w),
            });
            if !has {
                continue;
            }
        }
        if let Some(ref want) = name_f {
            let nm = row.name.clone().unwrap_or_else(|| row.id.clone());
            if !want
                .iter()
                .any(|w| nm.contains(w.as_str()) || row.id.starts_with(w.as_str()))
            {
                continue;
            }
        }
        out.push(serde_json::json!({
            "Id": row.id,
            "Names": [format!("/{}", row.name.clone().unwrap_or_else(|| row.id.clone()))],
            "Image": row.image_reference,
            "State": st,
            "Status": if running { "Up" } else { &row.status },
            "Labels": exec.labels,
        }));
        if let Some(lim) = limit {
            if out.len() >= lim {
                break;
            }
        }
    }
    Json(out).into_response()
}

async fn containers_create(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    body: axum::Json<models::CreateBody>,
) -> Response {
    let body = body.0;
    let image_str = match body.Image.clone().filter(|s| !s.is_empty()) {
        Some(i) => i,
        None => return err(StatusCode::BAD_REQUEST, "Image requise"),
    };
    // "~" préfixe Wings (strip, cf. container.go TrimPrefix "~").
    let image_str = image_str.strip_prefix('~').unwrap_or(&image_str);
    let img = match rudocker_core::reference::ImageRef::parse(image_str) {
        Ok(r) => r,
        Err(e) => return err(StatusCode::BAD_REQUEST, e.to_string()),
    };
    let store = rudocker_core::store::Store::new(state.root.clone());
    let stored = match store.load_image(&img) {
        Ok(Some(s)) => s,
        Ok(None) => return not_found("image", image_str),
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let image_cfg = store.load_config(&img).unwrap_or_default();
    let exec = models::ExecConfig::from_image_and_create(&image_cfg, &body);
    let backend = match pick_backend(&state.root) {
        Ok(b) => b,
        Err(e) => return e,
    };
    let src = rudocker_core::container::extracted_dir(
        &state.root,
        &img,
        &stored.meta.platform_os,
        &stored.meta.platform_arch,
    );
    let id = rudocker_core::generate_id();
    // Nom Docker : ?name= (strip '/'), sinon /<id12>.
    let raw_name = q.get("name").cloned().unwrap_or_default();
    let clean_name = raw_name.strip_prefix('/').unwrap_or(&raw_name);
    let name_opt: Option<&str> = if clean_name.is_empty() {
        None
    } else {
        Some(clean_name)
    };
    if let Some(n) = name_opt {
        if n.contains('/') || n.contains(' ') {
            return err(StatusCode::BAD_REQUEST, format!("nom invalide '{n}'"));
        }
    }
    let spec = match rudocker_core::container::create_container(
        &state.root,
        &id,
        name_opt,
        &img,
        &src,
        &backend,
        Some(rudocker_core::container::ContainerSource {
            kind: "image".to_string(),
            reference: img.to_string(),
        }),
    ) {
        Ok(s) => s,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let conn = match db(&state) {
        Ok(c) => c,
        Err(e) => return e,
    };
    // Nom déjà pris → 409 (rollback arbre).
    if let Err(e) = rudocker_state::insert_container(
        &conn,
        rudocker_state::NewContainer {
            id: &spec.id,
            name: spec.name.as_deref(),
            image_reference: &spec.image_reference,
            backend: &spec.backend,
        },
    ) {
        let _ = rudocker_core::container::remove_container_tree(&state.root, &spec.id);
        return err(StatusCode::CONFLICT, format!("nom déjà pris : {e}"));
    }
    let exec_json = serde_json::to_string(&exec).unwrap_or_else(|_| "{}".to_string());
    let _ = rudocker_state::set_container_config(&conn, &spec.id, &exec_json);
    let _ = rudocker_state::set_restart_policy(&conn, &spec.id, &exec.restart_policy);
    // Log vide pour le truncate de Wings (power.go).
    let _ = std::fs::File::create(lifecycle::log_path_for(&state.root, &spec.id));
    record_event(
        &state,
        models::EventRecord::container("create", &spec.id, &spec.image_reference),
    );
    (
        StatusCode::CREATED,
        Json(serde_json::json!({"Id": spec.id, "Warnings": []})),
    )
        .into_response()
}

async fn container_inspect(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let conn = match db(&state) {
        Ok(c) => c,
        Err(e) => return e,
    };
    let row = match rudocker_state::resolve_container(&conn, &id) {
        Ok(Some(r)) => r,
        _ => return not_found("container", &id),
    };
    let (running, pid) = reconcile(&conn, &state.children, &row);
    let exec = load_exec(&row);
    let docker_name = format!("/{}", row.name.clone().unwrap_or_else(|| row.id.clone()));
    let log = row.log_path.clone().unwrap_or_else(|| {
        lifecycle::log_path_for(&state.root, &row.id)
            .to_string_lossy()
            .to_string()
    });
    // Recalcule created (unix) depuis container.json si dispo.
    let created = rudocker_core::container::load_spec(&state.root, &row.id)
        .map(|s| s.created_at)
        .unwrap_or(row.created_at);
    let health = state
        .health
        .lock()
        .ok()
        .and_then(|m| m.get(&row.id).cloned())
        .filter(|h| h.status != "none")
        .map(|h| h.json());
    Json(models::inspect_json(
        &row.id,
        &docker_name,
        &row.image_reference,
        created,
        &exec,
        running,
        pid,
        row.exit_code,
        row.started_at.as_deref(),
        &log,
        health,
    ))
    .into_response()
}

async fn container_start(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let conn = match db(&state) {
        Ok(c) => c,
        Err(e) => return e,
    };
    let row = match rudocker_state::resolve_container(&conn, &id) {
        Ok(Some(r)) => r,
        _ => return not_found("container", &id),
    };
    let (running, _) = reconcile(&conn, &state.children, &row);
    if running {
        return StatusCode::NOT_MODIFIED.into_response();
    }
    match start_row(&state, &row).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => e,
    }
}
/// Backend stocké si valide et dispo, sinon auto (paliers).
#[allow(clippy::result_large_err)]
pub(crate) fn backend_for_row(
    state: &AppState,
    row: &rudocker_state::ContainerRow,
) -> Result<String, Response> {
    match row.backend.as_str() {
        "direct" => Ok("direct".to_string()),
        "native" => {
            if rudocker_runtime::tier::resolve(&state.root, "native").is_ok() {
                Ok("native".to_string())
            } else {
                pick_backend(&state.root)
            }
        }
        "proot" => {
            if rudocker_runtime::proot::find_proot(&state.root).is_some() {
                Ok("proot".to_string())
            } else {
                pick_backend(&state.root)
            }
        }
        "bwrap" => {
            if rudocker_runtime::bwrap::find_bwrap().is_some()
                && rudocker_runtime::bwrap::userns_enabled()
            {
                Ok("bwrap".to_string())
            } else {
                pick_backend(&state.root)
            }
        }
        b if is_oci_backend(b) => {
            if rudocker_runtime::oci::find_named(b).is_some() {
                Ok(row.backend.clone())
            } else {
                pick_backend(&state.root)
            }
        }
        _ => pick_backend(&state.root),
    }
}

/// Ressources HostConfig → limites cgroups du backend natif.
pub fn limits_from_resources(res: &serde_json::Value) -> rudocker_runtime::native::NativeResources {
    let get_i64 = |keys: &[&str]| -> Option<i64> {
        keys.iter()
            .find_map(|k| res.get(*k).and_then(|v| v.as_i64()))
    };
    let get_u64 = |keys: &[&str]| -> Option<u64> {
        keys.iter()
            .find_map(|k| res.get(*k).and_then(|v| v.as_u64()))
    };
    rudocker_runtime::native::NativeResources {
        memory_limit: get_i64(&["Memory"]),
        memory_swap: get_i64(&["MemorySwap"]),
        cpu_quota: get_i64(&["CpuQuota", "CPUQuota"]),
        cpu_period: get_u64(&["CpuPeriod", "CPUPeriod"]),
        cpu_shares: get_u64(&["CpuShares", "CPUShares"]),
        pids_limit: get_i64(&["PidsLimit"]),
    }
}

/// Construit le SpawnSpec proot/bwrap/direct/natif depuis une ligne conteneur + config.
pub(crate) fn spawn_spec_for(
    state: &AppState,
    row: &rudocker_state::ContainerRow,
    exec: &models::ExecConfig,
    backend: String,
) -> lifecycle::SpawnSpec {
    lifecycle::SpawnSpec {
        id: row.id.clone(),
        backend,
        rootfs: rudocker_core::container::container_rootfs(&state.root, &row.id),
        binds: exec.binds.clone(),
        workdir: if exec.workdir.is_empty() {
            None
        } else {
            Some(exec.workdir.clone())
        },
        emulate_root: exec.user == "root" || exec.user == "0",
        user: exec.user.clone(),
        limits: limits_from_resources(&exec.resources),
        env: exec
            .env
            .iter()
            .filter_map(|e| {
                e.split_once('=')
                    .map(|(k, v)| (k.to_string(), v.to_string()))
            })
            .collect(),
        argv: exec.final_argv(),
    }
}
/// Annule les proxies de ports publiés d'un conteneur (idempotent).
fn abort_proxies(state: &AppState, id: &str) {
    if let Ok(mut map) = state.proxies.lock() {
        if let Some(handles) = map.remove(id) {
            for h in handles {
                h.abort();
            }
        }
    }
}

/// Vérifie les collisions de ports et réserve les proxys nécessaires
/// (hôte ≠ conteneur). Refus explicite si un port <1024 est demandé hors root.
async fn prepare_published_ports(
    exec: &models::ExecConfig,
) -> Result<Vec<rudocker_network::BoundProxy>, String> {
    let low_ok = rudocker_runtime::tier::can_bind_low_ports();
    if exec.published_ports.is_empty() {
        for port in &exec.ports {
            if *port < 1024 && !low_ok {
                return Err(format!(
                    "port {port} <1024 indisponible sans root (palier 4 requis)"
                ));
            }
            if !rudocker_network::tcp_v4_free(*port) {
                return Err(format!(
                    "port {port} déjà alloué sur l'hôte (réseau partagé)"
                ));
            }
        }
        return Ok(Vec::new());
    }
    for p in &exec.published_ports {
        if p.host_port < 1024 && !low_ok {
            return Err(format!(
                "port hôte {} <1024 indisponible sans root (palier 4 requis)",
                p.host_port
            ));
        }
        let free = if p.proto == "udp" {
            rudocker_network::udp_v4_free(p.host_port)
        } else {
            rudocker_network::tcp_v4_free(p.host_port)
        };
        if !free {
            return Err(format!(
                "port {} ({}) déjà alloué sur l'hôte (réseau partagé)",
                p.host_port, p.proto
            ));
        }
    }
    let mut bound = Vec::new();
    for p in &exec.published_ports {
        if p.needs_proxy() {
            let b = rudocker_network::bind_proxy(p)
                .await
                .map_err(|e| e.to_string())?;
            bound.push(b);
        }
    }
    Ok(bound)
}

/// Démarre les proxys réservés et les rattache au PID du conteneur.
fn start_published_proxies(
    state: &AppState,
    id: &str,
    pid: u32,
    bound: Vec<rudocker_network::BoundProxy>,
) {
    let handles: Vec<tokio::task::AbortHandle> = bound
        .into_iter()
        .map(|b| rudocker_network::spawn_bound_proxy(b, pid).abort_handle())
        .collect();
    if handles.is_empty() {
        return;
    }
    if let Ok(mut map) = state.proxies.lock() {
        if let Some(old) = map.insert(id.to_string(), handles) {
            for h in old {
                h.abort();
            }
        }
    }
}

/// Factorisation du démarrage (handler start + moniteur restart).
/// Enregistre l'événement start et lève le marqueur d'arrêt manuel.
/// NOTE Send : aucune connexion SQLite n'est tenue à travers un await
/// (rusqlite::Connection n'est pas Sync) — on rouvre après le spawn.
/// allow(result_large_err) : les appelants retournent Response de toute façon.
#[allow(clippy::result_large_err)]
pub(crate) async fn start_row(
    state: &AppState,
    row: &rudocker_state::ContainerRow,
) -> Result<(), Response> {
    let exec = load_exec(row);
    let backend = backend_for_row(state, row)?;
    abort_proxies(state, &row.id);
    // Ports demandés : conflit = 500 façon Docker (réseau partagé hôte),
    // proxy userspace réservé pour les mappings hôte ≠ conteneur.
    let bound_proxies = match prepare_published_ports(&exec).await {
        Ok(b) => b,
        Err(e) => return Err(err(StatusCode::INTERNAL_SERVER_ERROR, e)),
    };
    if is_oci_backend(&backend) {
        return start_row_oci(state, row, &exec, &backend, bound_proxies).await;
    }
    let spec = spawn_spec_for(state, row, &exec, backend);
    match lifecycle::spawn_detached(&state.root, &row.id, &spec, &state.children).await {
        Ok((pid, started, writer)) => {
            let log = lifecycle::log_path_for(&state.root, &row.id)
                .to_string_lossy()
                .to_string();
            // Connexion fraîche APRÈS l'await (Send).
            if let Ok(conn2) = rudocker_state::open(&state.root) {
                let _ = rudocker_state::set_running(&conn2, &row.id, pid, &started, &log);
            }
            if let Ok(mut h) = state.stdin_handles.lock() {
                h.insert(row.id.clone(), writer);
            }
            if let Ok(mut m) = state.manual_stops.lock() {
                m.remove(&row.id);
            }
            start_published_proxies(state, &row.id, pid, bound_proxies);
            record_event(
                state,
                models::EventRecord::container("start", &row.id, &row.image_reference),
            );
            Ok(())
        }
        Err(e) => Err(err(StatusCode::INTERNAL_SERVER_ERROR, e)),
    }
}

/// Démarrage OCI (crun/runc/youki) : bundle + create/start + pid init.
#[allow(clippy::result_large_err)]
async fn start_row_oci(
    state: &AppState,
    row: &rudocker_state::ContainerRow,
    exec: &models::ExecConfig,
    backend: &str,
    bound_proxies: Vec<rudocker_network::BoundProxy>,
) -> Result<(), Response> {
    use rudocker_runtime::oci;
    let bin = oci::find_named(backend).ok_or_else(|| {
        err(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("binaire {backend} introuvable"),
        )
    })?;
    let (uid, gid) = lifecycle::parse_user(&exec.user);
    let env: Vec<String> = exec
        .env
        .iter()
        .filter(|e| e.contains('='))
        .cloned()
        .collect();
    let container_dir = rudocker_core::container::container_dir(&state.root, &row.id);
    let opts = oci::OciOptions {
        hostname: if exec.hostname.is_empty() {
            row.id.clone()
        } else {
            exec.hostname.clone()
        },
        args: exec.final_argv(),
        env,
        workdir: exec.workdir.clone(),
        uid,
        gid,
        binds: exec.binds.clone(),
        tmpfs: vec![],
        readonly_rootfs: false,
        no_new_privs: true,
        memory_limit: None,
        memory_reservation: None,
        memory_swap: None,
        cpu_quota: None,
        cpu_period: None,
        cpu_shares: None,
        pids_limit: None,
    };
    // Resources stockées (update/create) → cgroups.
    // Clés Docker tolérantes (CpuQuota/CPUQuota selon versions du SDK).
    let res = &exec.resources;
    let get_i64 = |keys: &[&str]| -> Option<i64> {
        keys.iter()
            .find_map(|k| res.get(*k).and_then(|v| v.as_i64()))
    };
    let get_u64 = |keys: &[&str]| -> Option<u64> {
        keys.iter()
            .find_map(|k| res.get(*k).and_then(|v| v.as_u64()))
    };
    let mut opts = opts;
    opts.memory_limit = get_i64(&["Memory"]);
    opts.memory_reservation = get_i64(&["MemoryReservation"]);
    opts.memory_swap = get_i64(&["MemorySwap"]);
    opts.cpu_quota = get_i64(&["CpuQuota", "CPUQuota"]);
    opts.cpu_period = get_u64(&["CpuPeriod", "CPUPeriod"]);
    opts.cpu_shares = get_u64(&["CpuShares", "CPUShares"]);
    opts.pids_limit = get_i64(&["PidsLimit"]);
    let run = lifecycle::OciRunSpec {
        bin,
        container_dir,
        rootfs: rudocker_core::container::container_rootfs(&state.root, &row.id),
        cgroup_path: rudocker_runtime::oci::default_cgroup_path(&row.id),
        opts,
    };
    match lifecycle::spawn_oci_detached(&state.root, &row.id, &run, &state.children).await {
        Ok(lifecycle::OciStarted::Running {
            pid,
            started,
            writer,
        }) => {
            let log = lifecycle::log_path_for(&state.root, &row.id)
                .to_string_lossy()
                .to_string();
            if let Ok(conn2) = rudocker_state::open(&state.root) {
                let _ = rudocker_state::set_running(&conn2, &row.id, pid, &started, &log);
            }
            if let Ok(mut h) = state.stdin_handles.lock() {
                h.insert(row.id.clone(), writer);
            }
            if let Ok(mut m) = state.manual_stops.lock() {
                m.remove(&row.id);
            }
            start_published_proxies(state, &row.id, pid, bound_proxies);
            record_event(
                state,
                models::EventRecord::container("start", &row.id, &row.image_reference),
            );
            Ok(())
        }
        // Process fugace (installer/one-shot) : marqué exited, code inconnu.
        Ok(lifecycle::OciStarted::ExitedEarly) => {
            if let Ok(conn2) = rudocker_state::open(&state.root) {
                let _ = rudocker_state::set_exited(&conn2, &row.id, -1);
            }
            record_event(
                state,
                models::EventRecord::container("die", &row.id, &row.image_reference),
            );
            Ok(())
        }
        Err(e) => Err(err(StatusCode::INTERNAL_SERVER_ERROR, e)),
    }
}

async fn container_stop(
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
    if !running {
        return StatusCode::NOT_MODIFIED.into_response();
    }
    let t: i64 = q.get("t").and_then(|s| s.parse().ok()).unwrap_or(10);
    let dead = lifecycle::stop_gracefully(pid, t).await;
    let code = match lifecycle::reap_if_exited(&state.children, &row.id) {
        Some(c) => c,
        None if !dead => {
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "stop : process toujours vivant",
            );
        }
        None => 143,
    };
    let _ = rudocker_state::set_exited(&conn, &row.id, code);
    abort_proxies(&state, &row.id);
    if let Ok(mut m) = state.manual_stops.lock() {
        m.insert(row.id.clone());
    }
    record_event(
        &state,
        models::EventRecord::container("die", &row.id, &row.image_reference),
    );
    record_event(
        &state,
        models::EventRecord::container("stop", &row.id, &row.image_reference),
    );
    StatusCode::NO_CONTENT.into_response()
}

async fn container_kill(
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
    if !running {
        return err(StatusCode::CONFLICT, "conteneur non démarré");
    }
    let sig = lifecycle::parse_signal(q.get("signal").map(String::as_str).unwrap_or("SIGKILL"));
    let _ = nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), sig);
    abort_proxies(&state, &row.id);
    // Laisse le reap à inspect/stop/wait (exit code réel).
    if let Ok(mut m) = state.manual_stops.lock() {
        m.insert(row.id.clone());
    }
    record_event(
        &state,
        models::EventRecord::container("kill", &row.id, &row.image_reference),
    );
    StatusCode::NO_CONTENT.into_response()
}

async fn container_wait(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let conn = match db(&state) {
        Ok(c) => c,
        Err(e) => return e,
    };
    let row = match rudocker_state::resolve_container(&conn, &id) {
        Ok(Some(r)) => r,
        _ => return not_found("container", &id),
    };
    loop {
        let (running, _) = reconcile(&conn, &state.children, &row);
        if !running {
            let code = rudocker_state::resolve_container(&conn, &row.id)
                .ok()
                .flatten()
                .and_then(|r| r.exit_code)
                .unwrap_or(-1);
            return Json(serde_json::json!({"StatusCode": code})).into_response();
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
}

async fn container_remove(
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
    if running {
        let force = q
            .get("force")
            .map(|s| s == "1" || s == "true")
            .unwrap_or(false);
        if !force {
            return err(
                StatusCode::CONFLICT,
                "conteneur en cours : ?force=1 pour forcer",
            );
        }
        lifecycle::stop_gracefully(pid, 2).await;
        let code = lifecycle::reap_if_exited(&state.children, &row.id).unwrap_or(137);
        let _ = rudocker_state::set_exited(&conn, &row.id, code);
        record_event(
            &state,
            models::EventRecord::container("die", &row.id, &row.image_reference),
        );
    }
    if let Ok(mut m) = state.manual_stops.lock() {
        m.insert(row.id.clone());
    }
    // Nettoyage côté runtime OCI (best-effort).
    if is_oci_backend(&row.backend) {
        if let Some(bin) = rudocker_runtime::oci::find_named(&row.backend) {
            lifecycle::oci_delete(&bin, &row.id).await;
        }
    }
    abort_proxies(&state, &row.id);
    let _ = rudocker_core::container::remove_container_tree(&state.root, &row.id);
    let _ = rudocker_state::remove_container(&conn, &row.id);
    if let Ok(mut h) = state.stdin_handles.lock() {
        h.remove(&row.id);
    }
    record_event(
        &state,
        models::EventRecord::container("destroy", &row.id, &row.image_reference),
    );
    StatusCode::NO_CONTENT.into_response()
}

async fn container_logs(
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
    let log = row
        .log_path
        .clone()
        .map(PathBuf::from)
        .unwrap_or_else(|| lifecycle::log_path_for(&state.root, &row.id));
    let tail = q.get("tail").cloned().unwrap_or_else(|| "all".to_string());
    let follow = q
        .get("follow")
        .map(|s| s == "1" || s == "true")
        .unwrap_or(false);
    if !follow {
        return match lifecycle::read_tail(&log, &tail) {
            Ok(text) => ([("content-type", "text/plain")], text).into_response(),
            Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
        };
    }
    // Follow : chunk initial puis polling croissance ; termine quand le client
    // se déconnecte, ou 30 s après fin du conteneur une fois drainé.
    let start = lifecycle::read_tail(&log, &tail).unwrap_or_default();
    let (tx, rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
    let root_clone = state.root.clone();
    let row_id = row.id.clone();
    tokio::spawn(async move {
        let _ = tx.send(Vec::from(start)).await;
        let mut offset: u64 = std::fs::metadata(&log).map(|m| m.len()).unwrap_or(0);
        let mut idle_ticks: u32 = 0;
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            let len = std::fs::metadata(&log).map(|m| m.len()).unwrap_or(offset);
            if len > offset {
                let take = (len - offset).min(256 * 1024);
                // Lecture synchrone brève (chunk ≤256 Ko) : simple et suffisante ici.
                let chunk: Vec<u8> = std::fs::File::open(&log)
                    .and_then(|mut f| {
                        use std::io::{Read, Seek};
                        f.seek(std::io::SeekFrom::Start(offset))?;
                        let mut b = vec![0u8; take as usize];
                        let n = f.read(&mut b)?;
                        b.truncate(n);
                        Ok(b)
                    })
                    .unwrap_or_default();
                if !chunk.is_empty() {
                    offset += chunk.len() as u64;
                    idle_ticks = 0;
                    if tx.send(chunk).await.is_err() {
                        break;
                    }
                    continue;
                }
            }
            if tx.is_closed() {
                break;
            }
            // Toutes les ~2 s : conteneur encore running ?
            idle_ticks += 1;
            if idle_ticks.is_multiple_of(10) {
                let finished = rudocker_state::open(&root_clone)
                    .ok()
                    .and_then(|c| {
                        rudocker_state::resolve_container(&c, &row_id)
                            .ok()
                            .flatten()
                    })
                    .map(|r| r.status != "running")
                    .unwrap_or(true);
                if finished && idle_ticks >= 150 {
                    break;
                }
                if !finished {
                    idle_ticks = 0;
                }
            }
        }
    });
    let stream = tokio_stream::wrappers::ReceiverStream::new(rx).map(Ok::<_, std::io::Error>);
    Body::from_stream(stream).into_response()
}

// ---------------------------------------------------------------- networks (simulés)

fn network_object(name: &str) -> serde_json::Value {
    use sha2::Digest;
    let mut h = sha2::Sha256::new();
    h.update(name.as_bytes());
    let id = hex::encode(h.finalize());
    serde_json::json!({
        "Name": name,
        "Id": id,
        "Driver": "bridge",
        "EnableIPv6": name == "pterodactyl_nw",
        "Internal": false,
        "IPAM": {"Driver": "default", "Config": [
            {"Subnet": "172.18.0.0/16", "Gateway": "172.18.0.1"},
        ]},
        "Options": {"com.docker.network.bridge.name": "pterodactyl0"},
    })
}

async fn network_inspect(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    // pterodactyl_nw existe toujours (simulé) ; les autres si créés.
    let known = state
        .networks
        .lock()
        .map(|s| s.contains(&id))
        .unwrap_or(false);
    if id == "pterodactyl_nw" || known {
        return Json(network_object(&id)).into_response();
    }
    not_found("network", &id)
}

async fn network_create(
    State(state): State<Arc<AppState>>,
    body: axum::Json<serde_json::Value>,
) -> Response {
    let name = body
        .get("Name")
        .and_then(|n| n.as_str())
        .unwrap_or("pterodactyl_nw")
        .to_string();
    if let Ok(mut set) = state.networks.lock() {
        set.insert(name.clone());
    }
    (
        StatusCode::CREATED,
        Json(serde_json::json!({"Id": network_object(&name)["Id"], "Warning": ""})),
    )
        .into_response()
}

// ---------------------------------------------------------------- serve

// ---------------------------------------------------------------- Phase 7 (Portainer/Dockge)

/// POST /containers/{id}/restart?t= : stop (sans marqueur manuel) + start.
async fn container_restart(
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
    if running {
        let t: i64 = q.get("t").and_then(|s| s.parse().ok()).unwrap_or(10);
        let dead = lifecycle::stop_gracefully(pid, t).await;
        let code = match lifecycle::reap_if_exited(&state.children, &row.id) {
            Some(c) => c,
            None if !dead => {
                return err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "restart : stop impossible",
                );
            }
            None => 143,
        };
        let _ = rudocker_state::set_exited(&conn, &row.id, code);
    }
    // Re-résout (frais) puis démarre ; start_row lève le marqueur manuel.
    let fresh = match rudocker_state::resolve_container(&conn, &row.id) {
        Ok(Some(r)) => r,
        _ => return not_found("container", &row.id),
    };
    match start_row(&state, &fresh).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => e,
    }
}

/// POST /containers/{id}/rename?name= (409 si pris).
async fn container_rename(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let name = q.get("name").cloned().unwrap_or_default();
    let clean = name.strip_prefix('/').unwrap_or(&name);
    if clean.is_empty() || clean.contains('/') || clean.contains(' ') {
        return err(StatusCode::BAD_REQUEST, "nom invalide");
    }
    let conn = match db(&state) {
        Ok(c) => c,
        Err(e) => return e,
    };
    let row = match rudocker_state::resolve_container(&conn, &id) {
        Ok(Some(r)) => r,
        _ => return not_found("container", &id),
    };
    if let Ok(Some(other)) = rudocker_state::resolve_container(&conn, clean) {
        if other.id != row.id {
            return err(StatusCode::CONFLICT, format!("nom '{clean}' déjà pris"));
        }
    }
    match conn.execute(
        "UPDATE containers SET name=?1 WHERE id=?2",
        rusqlite::params![clean, row.id],
    ) {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => err(StatusCode::CONFLICT, format!("rename : {e}")),
    }
}

/// GET /containers/{id}/top : processus de l'arbre (Titres + lignes).
async fn container_top(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let conn = match db(&state) {
        Ok(c) => c,
        Err(e) => return e,
    };
    let row = match rudocker_state::resolve_container(&conn, &id) {
        Ok(Some(r)) => r,
        _ => return not_found("container", &id),
    };
    let (running, pid) = reconcile(&conn, &state.children, &row);
    let mut procs = Vec::new();
    if running {
        for p in lifecycle::process_tree(pid) {
            let cmdline = std::fs::read(format!("/proc/{}/cmdline", p.pid))
                .ok()
                .map(|b| {
                    String::from_utf8_lossy(&b)
                        .replace('\0', " ")
                        .trim()
                        .to_string()
                })
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "[kernel]".to_string());
            procs.push(vec![p.pid.to_string(), cmdline]);
        }
    }
    axum::Json(serde_json::json!({"Titles": ["PID", "CMD"], "Processes": procs})).into_response()
}

/// POST /containers/prune : supprime les arrêtés.
async fn containers_prune(State(state): State<Arc<AppState>>) -> Response {
    let conn = match db(&state) {
        Ok(c) => c,
        Err(e) => return e,
    };
    let list = rudocker_state::list_containers(&conn).unwrap_or_default();
    let mut deleted = Vec::new();
    let mut space: u64 = 0;
    for row in &list {
        let (running, _) = reconcile(&conn, &state.children, row);
        if running {
            continue;
        }
        let dir = rudocker_core::container::container_dir(&state.root, &row.id);
        space += dir_size(&dir);
        let _ = rudocker_core::container::remove_container_tree(&state.root, &row.id);
        let _ = rudocker_state::remove_container(&conn, &row.id);
        deleted.push(row.id.clone());
    }
    axum::Json(serde_json::json!({"ContainersDeleted": deleted, "SpaceReclaimed": space}))
        .into_response()
}

fn dir_size(dir: &std::path::Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        if let Ok(entries) = std::fs::read_dir(&d) {
            for e in entries.flatten() {
                let p = e.path();
                if p.is_dir() && !p.is_symlink() {
                    stack.push(p);
                } else if let Ok(m) = std::fs::symlink_metadata(&p) {
                    total += m.len();
                }
            }
        }
    }
    total
}

/// GET /images/{name}/json : inspect image.
async fn image_inspect(State(state): State<Arc<AppState>>, Path(name): Path<String>) -> Response {
    let img = match rudocker_core::reference::ImageRef::parse(&name) {
        Ok(r) => r,
        Err(e) => return err(StatusCode::BAD_REQUEST, e.to_string()),
    };
    let store = rudocker_core::store::Store::new(state.root.clone());
    let stored = match store.load_image(&img) {
        Ok(Some(s)) => s,
        _ => return not_found("image", &name),
    };
    let config: serde_json::Value = store
        .load_config(&img)
        .and_then(|c| serde_json::to_value(c).ok())
        .unwrap_or(serde_json::json!({}));
    axum::Json(serde_json::json!({
        "Id": stored.meta.config_digest,
        "RepoTags": [stored.meta.reference],
        "RepoDigests": stored.meta.manifest_digest.clone().map(|d| {
            vec![format!("{}@{}",
                stored.meta.reference.split_once(':').map(|(r, _)| r).unwrap_or(&stored.meta.reference), d)]
        }).unwrap_or_default(),
        "Created": 0,
        "Size": 0,
        "Architecture": stored.meta.platform_arch,
        "Os": stored.meta.platform_os,
        "Config": config,
    }))
    .into_response()
}

/// DELETE /images/{name}?force= : rmi (refuse si utilisée sauf force).
async fn image_remove(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let force = q
        .get("force")
        .map(|s| s == "1" || s == "true")
        .unwrap_or(false);
    let img = match rudocker_core::reference::ImageRef::parse(&name) {
        Ok(r) => r,
        Err(e) => return err(StatusCode::BAD_REQUEST, e.to_string()),
    };
    let store = rudocker_core::store::Store::new(state.root.clone());
    let stored = match store.load_image(&img) {
        Ok(Some(s)) => s,
        _ => return not_found("image", &name),
    };
    let conn = match db(&state) {
        Ok(c) => c,
        Err(e) => return e,
    };
    let used: Vec<String> = rudocker_state::list_containers(&conn)
        .unwrap_or_default()
        .iter()
        .filter(|c| c.image_reference == stored.meta.reference)
        .map(|c| c.id.clone())
        .collect();
    if !used.is_empty() && !force {
        return err(
            StatusCode::CONFLICT,
            format!("image utilisée par {} (force pour forcer)", used.join(",")),
        );
    }
    let others = store.list_images().unwrap_or_default();
    let mut keep = std::collections::HashSet::new();
    for o in &others {
        if o.meta.reference == stored.meta.reference {
            continue;
        }
        keep.insert(o.meta.config_digest.clone());
        for l in &o.meta.layers {
            keep.insert(l.clone());
        }
    }
    let mut digests = vec![stored.meta.config_digest.clone()];
    digests.extend(stored.meta.layers.clone());
    for d in &digests {
        if !keep.contains(d) {
            let _ = std::fs::remove_file(store.blob_path(d));
        }
    }
    let _ = std::fs::remove_file(&stored.meta_path);
    let rootfs = rudocker_core::container::extracted_dir(
        &state.root,
        &img,
        &stored.meta.platform_os,
        &stored.meta.platform_arch,
    );
    if rootfs.exists() {
        let _ = std::fs::remove_dir_all(&rootfs);
    }
    let _ = rudocker_state::delete_image(&conn, &stored.meta.reference);
    axum::Json(serde_json::json!({"Untagged": stored.meta.reference, "Deleted": stored.meta.config_digest}))
        .into_response()
}

/// POST /images/prune : supprime les images non référencées.
async fn images_prune(State(state): State<Arc<AppState>>) -> Response {
    let conn = match db(&state) {
        Ok(c) => c,
        Err(e) => return e,
    };
    let store = rudocker_core::store::Store::new(state.root.clone());
    let used: std::collections::HashSet<String> = rudocker_state::list_containers(&conn)
        .unwrap_or_default()
        .iter()
        .map(|c| c.image_reference.clone())
        .collect();
    let mut deleted = Vec::new();
    let mut space = 0u64;
    for s in store.list_images().unwrap_or_default() {
        if used.contains(&s.meta.reference) {
            continue;
        }
        let mut digests = vec![s.meta.config_digest.clone()];
        digests.extend(s.meta.layers.clone());
        for d in &digests {
            let p = store.blob_path(d);
            space += std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
            let _ = std::fs::remove_file(&p);
        }
        let _ = std::fs::remove_file(&s.meta_path);
        let _ = rudocker_state::delete_image(&conn, &s.meta.reference);
        deleted.push(
            serde_json::json!({"Untagged": s.meta.reference, "Deleted": s.meta.config_digest}),
        );
    }
    axum::Json(serde_json::json!({"ImagesDeleted": deleted, "SpaceReclaimed": space}))
        .into_response()
}

// ---------------------------------------------------------------- volumes (nommés, locaux)

fn volumes_dir(root: &std::path::Path) -> PathBuf {
    root.join("volumes")
}

fn volume_json(name: &str, root: &std::path::Path) -> serde_json::Value {
    serde_json::json!({
        "Name": name,
        "Driver": "local",
        "Mountpoint": volumes_dir(root).join(name).join("_data").to_string_lossy(),
        "Labels": {},
    })
}

async fn volumes_list(State(state): State<Arc<AppState>>) -> Response {
    let base = volumes_dir(&state.root);
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&base) {
        for e in entries.flatten() {
            if e.path().is_dir() {
                if let Some(n) = e.file_name().to_str() {
                    out.push(volume_json(n, &state.root));
                }
            }
        }
    }
    axum::Json(serde_json::json!({"Volumes": out, "Warnings": []})).into_response()
}

async fn volume_create(
    State(state): State<Arc<AppState>>,
    body: axum::Json<serde_json::Value>,
) -> Response {
    let name = body
        .get("Name")
        .and_then(|n| n.as_str())
        .unwrap_or("")
        .to_string();
    if name.is_empty() || name.contains('/') {
        return err(StatusCode::BAD_REQUEST, "nom de volume invalide");
    }
    let data = volumes_dir(&state.root).join(&name).join("_data");
    if let Err(e) = std::fs::create_dir_all(&data) {
        return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    (
        StatusCode::CREATED,
        axum::Json(volume_json(&name, &state.root)),
    )
        .into_response()
}

async fn volume_inspect(State(state): State<Arc<AppState>>, Path(name): Path<String>) -> Response {
    let data = volumes_dir(&state.root).join(&name).join("_data");
    if !data.is_dir() {
        return not_found("volume", &name);
    }
    axum::Json(volume_json(&name, &state.root)).into_response()
}

async fn volume_remove(State(state): State<Arc<AppState>>, Path(name): Path<String>) -> Response {
    let dir = volumes_dir(&state.root).join(&name);
    if !dir.exists() {
        return not_found("volume", &name);
    }
    // Refuse si un conteneur référence le volume (bind exact du _data).
    let needle = dir.join("_data").to_string_lossy().to_string();
    if let Ok(conn) = rudocker_state::open(&state.root) {
        for row in rudocker_state::list_containers(&conn).unwrap_or_default() {
            let exec: models::ExecConfig =
                serde_json::from_str(&row.config_json).unwrap_or_default();
            if exec.binds.iter().any(|(h, _)| h == &needle) {
                return err(
                    StatusCode::CONFLICT,
                    format!("volume utilisé par {}", row.id),
                );
            }
        }
    }
    match std::fs::remove_dir_all(&dir) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// GET /networks : simulés (pterodactyl_nw + créés).
async fn networks_list(State(state): State<Arc<AppState>>) -> Response {
    let mut names = vec!["pterodactyl_nw".to_string()];
    if let Ok(set) = state.networks.lock() {
        for n in set.iter() {
            if n != "pterodactyl_nw" {
                names.push(n.clone());
            }
        }
    }
    names.sort();
    axum::Json(names.iter().map(|n| network_object(n)).collect::<Vec<_>>()).into_response()
}

/// POST /auth : accepté sans vérification (registres publics + Bearer auto).
/// Documenté : rudocker ne gère pas de comptes, le token est ignoré.
async fn auth_check(body: axum::Json<serde_json::Value>) -> Response {
    let _ = body;
    axum::Json(serde_json::json!({"Status": "Login Succeeded", "IdentityToken": ""}))
        .into_response()
}

pub async fn serve(root: PathBuf) -> Result<(), String> {
    rudocker_state::open(&root).map_err(|e| format!("sqlite: {e}"))?;
    rudocker_core::store::Store::new(root.clone())
        .ensure_dirs()
        .map_err(|e| e.to_string())?;
    // Réconciliation au boot : process orphelins adoptés si vivants, sinon -1.
    if let Ok(conn) = rudocker_state::open(&root) {
        if let Ok(list) = rudocker_state::list_containers(&conn) {
            for row in list.iter().filter(|r| r.status == "running") {
                match row.pid {
                    Some(pid) if lifecycle::is_alive(pid) => {
                        tracing::warn!("{} : process {} adopté (démon redémarré)", row.id, pid);
                    }
                    _ => {
                        let _ = rudocker_state::set_exited(&conn, &row.id, -1);
                        tracing::warn!("{} : marqué exited(-1) au boot (process perdu)", row.id);
                    }
                }
            }
        }
    }
    let sock = socket_path(&root);
    if sock.exists() {
        std::fs::remove_file(&sock).map_err(|e| format!("socket : {e}"))?;
    }
    let listener = tokio::net::UnixListener::bind(&sock)
        .map_err(|e| format!("bind {} : {e}", sock.display()))?;
    tracing::info!("démon sur {}", sock.display());
    let (event_tx, _) = tokio::sync::broadcast::channel::<models::EventRecord>(256);
    let app_state = Arc::new(AppState {
        root,
        children: ChildMap::default(),
        networks: Arc::new(Mutex::new(HashSet::new())),
        stdin_handles: Arc::new(Mutex::new(HashMap::new())),
        execs: Arc::new(Mutex::new(HashMap::new())),
        exec_children: Arc::new(Mutex::new(HashMap::new())),
        events: Arc::new(Mutex::new(std::collections::VecDeque::new())),
        event_tx,
        manual_stops: Arc::new(Mutex::new(HashSet::new())),
        restarts: Arc::new(Mutex::new(HashMap::new())),
        health: Arc::new(Mutex::new(HashMap::new())),
        proxies: Arc::new(Mutex::new(HashMap::new())),
    });
    // Moniteur restart policies (Phase 4) + healthchecks (Phase 7).
    tokio::spawn(ops::restart_monitor(app_state.clone()));
    tokio::spawn(ops::health_monitor(app_state.clone()));
    let app = Router::new()
        .route("/_ping", get(ping))
        .route("/version", get(version))
        .route("/info", get(info))
        .route("/events", get(ops::events))
        .route("/images/json", get(images_list))
        .route("/images/create", post(images_create))
        .route("/containers/json", get(containers_list))
        .route("/containers/create", post(containers_create))
        .route("/containers/{id}/json", get(container_inspect))
        .route("/containers/{id}/start", post(container_start))
        .route("/containers/{id}/stop", post(container_stop))
        .route("/containers/{id}/kill", post(container_kill))
        .route("/containers/{id}/wait", post(container_wait))
        .route("/containers/{id}/update", post(ops::container_update))
        .route("/containers/{id}/restart", post(container_restart))
        .route("/containers/{id}/rename", post(container_rename))
        .route("/containers/{id}/top", get(container_top))
        .route("/containers/{id}/attach", post(console::container_attach))
        .route("/containers/{id}/exec", post(console::exec_create))
        .route("/containers/prune", post(containers_prune))
        .route("/exec/{id}/start", post(console::exec_start))
        .route("/exec/{id}/json", get(console::exec_inspect))
        .route("/containers/{id}/stats", get(ops::container_stats))
        .route("/containers/{id}", delete(container_remove))
        .route("/containers/{id}/logs", get(container_logs))
        .route("/images/{name}/json", get(image_inspect))
        .route("/images/{name}", delete(image_remove))
        .route("/images/prune", post(images_prune))
        .route("/volumes", get(volumes_list))
        .route("/volumes/create", post(volume_create))
        .route("/volumes/{name}", get(volume_inspect))
        .route("/volumes/{name}", delete(volume_remove))
        .route("/networks", get(networks_list))
        .route("/networks/create", post(network_create))
        .route("/networks/{id}", get(network_inspect))
        .route("/auth", post(auth_check))
        .with_state(app_state);
    // Boucle hyper manuelle : le strip de version DOIT tourner AVANT le matching
    // (Router::layer enveloppe les handlers après matching — inutilisable ici).
    // StripVersion convertit Incoming→Body, retire /vM.m, puis délègue au router.
    loop {
        let (stream, _) = listener
            .accept()
            .await
            .map_err(|e| format!("accept : {e}"))?;
        let app = app.clone();
        tokio::spawn(async move {
            if let Err(e) = hyper::server::conn::http1::Builder::new()
                .serve_connection(
                    hyper_util::rt::TokioIo::new(stream),
                    StripVersion { inner: app },
                )
                // Indispensable pour les hijack attach/exec (101/Upgrade: tcp).
                .with_upgrades()
                .await
            {
                tracing::debug!("connexion: {e}");
            }
        });
    }
}

/// Service hyper : retire le préfixe d'API versionné (`/vM.m`, comportement Docker
/// pour la négociation client) puis délègue au router axum.
#[derive(Clone)]
struct StripVersion {
    inner: Router,
}

impl hyper::service::Service<axum::http::Request<hyper::body::Incoming>> for StripVersion {
    type Response = Response;
    type Error = std::convert::Infallible;
    type Future =
        std::pin::Pin<Box<dyn std::future::Future<Output = Result<Response, Self::Error>> + Send>>;

    fn call(&self, req: axum::http::Request<hyper::body::Incoming>) -> Self::Future {
        let inner = self.inner.clone();
        Box::pin(async move {
            use tower::ServiceExt;
            let (mut parts, incoming) = req.into_parts();
            if let Some(rest) = strip_version_prefix(parts.uri.path()) {
                let query = parts
                    .uri
                    .query()
                    .map(|q| format!("?{q}"))
                    .unwrap_or_default();
                if let Ok(uri) = format!("{rest}{query}").parse::<axum::http::Uri>() {
                    parts.uri = uri;
                }
            }
            let req = axum::http::Request::from_parts(parts, axum::body::Body::new(incoming));
            inner.oneshot(req).await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::strip_version_prefix;

    #[test]
    fn version_prefix_stripped() {
        assert_eq!(strip_version_prefix("/v1.44/_ping"), Some("/_ping"));
        assert_eq!(
            strip_version_prefix("/v1.24/containers/json"),
            Some("/containers/json")
        );
        assert_eq!(strip_version_prefix("/_ping"), None);
        assert_eq!(strip_version_prefix("/version"), None);
        assert_eq!(strip_version_prefix("/vv1/x"), None);
        assert_eq!(strip_version_prefix("/v1/x"), None);
    }
}
