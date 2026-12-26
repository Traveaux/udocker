//! Attach hijack (101/Upgrade: tcp, vérité SDK v28.5.2) + exec create/start/inspect.
//! TTY → flux brut ; non-TTY → multiplexé 8 octets (stdcopy).
//! Dégradés documentés : pas de vrai pty (raw framing), stdin attach via fifo,
//! logs fusionnés stdout+stderr (framés stream 1 en non-TTY).

use super::{backend_for_row, db, load_exec, not_found, reconcile, record_event, AppState};
use axum::body::Body;
use axum::extract::{Path, Query, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Trame multiplexée Docker : STREAM_TYPE(1) + 3 zéros + taille BE32 + payload.
pub(crate) fn frame_mux(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.push(1u8);
    out.extend_from_slice(&[0, 0, 0]);
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

fn wants_hijack(req: &Request) -> bool {
    req.headers()
        .get("upgrade")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.eq_ignore_ascii_case("tcp"))
        .unwrap_or(false)
}

fn hijack_response(tty: bool) -> Response {
    let media = if tty {
        "application/vnd.docker.raw-stream"
    } else {
        "application/vnd.docker.multiplexed-stream"
    };
    axum::http::Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header("Connection", "Upgrade")
        .header("Upgrade", "tcp")
        .header("Content-Type", media)
        .body(Body::empty())
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

// ---------------------------------------------------------------- attach

pub(crate) async fn container_attach(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    req: Request,
) -> Response {
    let conn = match db(&state) {
        Ok(c) => c,
        Err(e) => return e,
    };
    let row = match rudocker_state::resolve_container(&conn, &id) {
        Ok(Some(r)) => r,
        _ => return not_found("container", &id),
    };
    if !wants_hijack(&req) {
        return super::err(
            StatusCode::BAD_REQUEST,
            "attach exige Upgrade: tcp (hijack)",
        );
    }
    let flag = |k: &str| q.get(k).map(|s| s == "1" || s == "true").unwrap_or(false);
    let do_stdin = flag("stdin");
    // stdout/stderr absents → true (défaut Docker raisonnable).
    let do_out = match (q.get("stdout"), q.get("stderr")) {
        (None, None) => true,
        (o, e) => {
            o.map(|s| s == "1" || s == "true").unwrap_or(false)
                || e.map(|s| s == "1" || s == "true").unwrap_or(false)
        }
    };
    let dump_logs = flag("logs");
    let _stream = flag("stream");
    let exec = load_exec(&row);
    let tty = exec.tty;
    let (running_now, _) = reconcile(&conn, &state.children, &row);
    let log_path = row
        .log_path
        .clone()
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| super::lifecycle::log_path_for(&state.root, &row.id));
    // Writer fifo pour stdin (clone du handle tenu, ou ouverture fraîche).
    let fifo: Option<std::fs::File> = if do_stdin && running_now {
        state
            .stdin_handles
            .lock()
            .ok()
            .and_then(|h| h.get(&row.id).and_then(|f| f.try_clone().ok()))
            .or_else(|| {
                super::lifecycle::ensure_stdin_fifo(&state.root, &row.id)
                    .ok()
                    .and_then(|p| super::lifecycle::open_fifo_rw(&p).ok())
            })
    } else {
        None
    };
    let start_offset: u64 = if dump_logs {
        0
    } else {
        std::fs::metadata(&log_path).map(|m| m.len()).unwrap_or(0)
    };
    let state_clone = state.clone();
    let row_id = row.id.clone();
    // NOTE hyper : on() prend l'extension SANS attendre ; l'await se fait dans
    // la tâche (il se complète quand on répond 101 ci-dessous).
    let on_upgrade = hyper::upgrade::on(req);
    tokio::spawn(async move {
        let upgraded = match on_upgrade.await {
            Ok(u) => u,
            Err(e) => {
                tracing::warn!("attach upgrade: {e}");
                return;
            }
        };
        let (mut rd, mut wr) = tokio::io::split(hyper_util::rt::TokioIo::new(upgraded));
        let mut fifo = fifo;
        let mut offset = start_offset;
        let mut idle: u32 = 0;
        // Si déjà arrêté au départ, on draine une fois puis on sort vite.
        let mut exited_grace: u32 = 0;
        loop {
            tokio::select! {
                biased;
                r = async {
                    let mut buf = vec![0u8; 32768];
                    rd.read(&mut buf).await.map(|n| { buf.truncate(n); buf })
                } => {
                    match r {
                        Ok(chunk) if !chunk.is_empty() => {
                            if let Some(f) = fifo.as_mut() {
                                use std::io::Write;
                                let _ = f.write_all(&chunk);
                            }
                            idle = 0;
                        }
                        _ => break, // EOF client (detach) ou erreur.
                    }
                }
                _ = tokio::time::sleep(std::time::Duration::from_millis(200)) => {
                    if do_out {
                        let len = std::fs::metadata(&log_path).map(|m| m.len()).unwrap_or(offset);
                        if len > offset {
                            let take = (len - offset).min(256 * 1024);
                            let chunk: Vec<u8> = std::fs::File::open(&log_path)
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
                                idle = 0;
                                let out = if tty { chunk } else { frame_mux(&chunk) };
                                if wr.write_all(&out).await.is_err() {
                                    break;
                                }
                                continue;
                            }
                        }
                    }
                    // Fin : conteneur arrêté + drainé (grâce ~6 s), ou client parti.
                    idle += 1;
                    // Vérifie l'état réel toutes les ~2 s.
                    if idle.is_multiple_of(10) {
                        let still_running = rudocker_state::open(&state_clone.root)
                            .ok()
                            .and_then(|c| {
                                rudocker_state::resolve_container(&c, &row_id)
                                    .ok()
                                    .flatten()
                                    .map(|r| reconcile(&c, &state_clone.children, &r).0)
                            })
                            .unwrap_or(false);
                        if !still_running {
                            exited_grace += 1;
                            if exited_grace >= 3 {
                                break;
                            }
                        } else {
                            exited_grace = 0;
                        }
                    }
                    if idle >= 900 {
                        break; // 3 min sans activité : garde-fou.
                    }
                }
            }
        }
    });
    hijack_response(tty)
}

// ---------------------------------------------------------------- exec

/// allow(result_large_err) : les handlers axum retournent Response de toute façon.
#[allow(clippy::result_large_err)]
fn parse_env_strict(list: &[String]) -> Result<Vec<(String, String)>, Response> {
    let mut out = Vec::new();
    for e in list {
        match e.split_once('=') {
            Some((k, v)) if !k.is_empty() => out.push((k.to_string(), v.to_string())),
            _ => {
                return Err(super::err(
                    StatusCode::BAD_REQUEST,
                    format!("env exec invalide (KEY=VAL requis) : '{e}'"),
                ));
            }
        }
    }
    Ok(out)
}

pub(crate) async fn exec_create(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: axum::Json<super::models::ExecCreateBody>,
) -> Response {
    let conn = match db(&state) {
        Ok(c) => c,
        Err(e) => return e,
    };
    let row = match rudocker_state::resolve_container(&conn, &id) {
        Ok(Some(r)) => r,
        _ => return not_found("container", &id),
    };
    let (running, _) = reconcile(&conn, &state.children, &row);
    if !running {
        return super::err(StatusCode::CONFLICT, "conteneur non démarré");
    }
    let cmd = body.Cmd.clone().unwrap_or_default();
    if cmd.is_empty() {
        return super::err(StatusCode::BAD_REQUEST, "Cmd requise");
    }
    let env = match parse_env_strict(&body.Env.clone().unwrap_or_default()) {
        Ok(e) => e,
        Err(r) => return r,
    };
    let exec_id = format!("exec-{}", &rudocker_core::generate_id()[..12]);
    let rec = super::models::ExecRecord {
        id: exec_id.clone(),
        container_id: row.id.clone(),
        cmd,
        env,
        user: body.User.clone().unwrap_or_default(),
        workdir: body.WorkingDir.clone(),
        tty: body.Tty.unwrap_or(false),
        running: false,
        exit_code: None,
        pid: None,
    };
    if let Ok(mut m) = state.execs.lock() {
        m.insert(exec_id.clone(), rec);
    }
    record_event(
        &state,
        super::models::EventRecord {
            Type: "container".to_string(),
            Action: "exec_create".to_string(),
            Actor: serde_json::json!({"ID": row.id, "Attributes": {"execID": exec_id}}),
            status: "exec_create".to_string(),
            id: exec_id.clone(),
            from: row.image_reference.clone(),
            time: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0),
            timeNano: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as i64)
                .unwrap_or(0),
        },
    );
    (
        StatusCode::CREATED,
        axum::Json(serde_json::json!({"Id": exec_id})),
    )
        .into_response()
}

/// Argv + env pour un exec (backend du conteneur, binds/montages hérités).
type ExecParts = (Vec<String>, Vec<(String, String)>);

/// Forme d'exécution : classique (argv + env process) ou OCI (`crun exec`,
/// env/user/cwd déjà dans argv).
enum ExecRun {
    Classic(ExecParts),
    Oci(Vec<String>),
}

/// Résout la forme d'exécution selon le backend du conteneur.
#[allow(clippy::result_large_err)]
fn exec_run_parts(
    state: &AppState,
    row: &rudocker_state::ContainerRow,
    rec: &super::models::ExecRecord,
) -> Result<ExecRun, Response> {
    if super::is_oci_backend(&row.backend) {
        let bin = rudocker_runtime::oci::find_named(&row.backend).ok_or_else(|| {
            super::err(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("binaire {} introuvable", row.backend),
            )
        })?;
        let mut argv = vec![bin.to_string_lossy().to_string(), "exec".to_string()];
        if !rec.user.is_empty() {
            let (uid, gid) = super::lifecycle::parse_user(&rec.user);
            argv.push("--user".to_string());
            argv.push(format!("{uid}:{gid}"));
        }
        for (k, v) in &rec.env {
            argv.push("--env".to_string());
            argv.push(format!("{k}={v}"));
        }
        if let Some(w) = rec.workdir.clone().filter(|w| !w.is_empty()) {
            argv.push("--cwd".to_string());
            argv.push(w);
        }
        argv.push(row.id.clone());
        argv.extend(rec.cmd.clone());
        return Ok(ExecRun::Oci(argv));
    }
    Ok(ExecRun::Classic(exec_spawn_parts(state, row, rec)?))
}
/// allow(result_large_err) : les handlers axum retournent Response de toute façon.
#[allow(clippy::result_large_err)]
fn exec_spawn_parts(
    state: &AppState,
    row: &rudocker_state::ContainerRow,
    rec: &super::models::ExecRecord,
) -> Result<ExecParts, Response> {
    let backend = backend_for_row(state, row)?;
    let exec_cfg = load_exec(row);
    // Env conteneur + override exec (exec gagne).
    let mut env_map: HashMap<String, String> = exec_cfg
        .env
        .iter()
        .filter_map(|e| {
            e.split_once('=')
                .map(|(k, v)| (k.to_string(), v.to_string()))
        })
        .collect();
    for (k, v) in &rec.env {
        env_map.insert(k.clone(), v.clone());
    }
    let env: Vec<(String, String)> = env_map.into_iter().collect();
    let workdir = rec.workdir.clone().filter(|w| !w.is_empty()).or_else(|| {
        if exec_cfg.workdir.is_empty() {
            None
        } else {
            Some(exec_cfg.workdir.clone())
        }
    });
    let user = if rec.user.is_empty() {
        exec_cfg.user.clone()
    } else {
        rec.user.clone()
    };
    let spec = super::lifecycle::SpawnSpec {
        id: row.id.clone(),
        backend,
        rootfs: rudocker_core::container::container_rootfs(&state.root, &row.id),
        binds: exec_cfg.binds.clone(),
        workdir,
        emulate_root: user == "root" || user == "0",
        user,
        limits: Default::default(),
        env: env.clone(),
        argv: rec.cmd.clone(),
    };
    let argv = super::lifecycle::build_backend_argv(&state.root, &spec)
        .map_err(|e| super::err(StatusCode::SERVICE_UNAVAILABLE, e))?;
    Ok((argv, env))
}

pub(crate) async fn exec_start(
    State(state): State<Arc<AppState>>,
    Path(exec_id): Path<String>,
    req: axum::extract::Request,
) -> Response {
    let rec = match state
        .execs
        .lock()
        .ok()
        .and_then(|m| m.get(&exec_id).cloned())
    {
        Some(r) => r,
        None => return not_found("exec", &exec_id),
    };
    if rec.running {
        return super::err(StatusCode::CONFLICT, "exec déjà démarré");
    }
    if rec.exit_code.is_some() {
        return super::err(StatusCode::CONFLICT, "exec déjà terminé (non réutilisable)");
    }
    // Le corps est lu dans exec_start_inner (la requête y est consommée une fois).
    exec_start_inner(state, exec_id, rec, req).await
}

async fn exec_start_inner(
    state: Arc<AppState>,
    exec_id: String,
    rec: super::models::ExecRecord,
    req: axum::extract::Request,
) -> Response {
    // Relit le corps depuis la requête (consommée une fois ici).
    let (parts, body) = req.into_parts();
    let body_bytes = match axum::body::to_bytes(body, 8192).await {
        Ok(b) => b,
        Err(e) => return super::err(StatusCode::BAD_REQUEST, format!("corps : {e}")),
    };
    let start_cfg: super::models::ExecStartBody =
        serde_json::from_slice(&body_bytes).unwrap_or_default();
    let conn = match db(&state) {
        Ok(c) => c,
        Err(e) => return e,
    };
    let row = match rudocker_state::resolve_container(&conn, &rec.container_id) {
        Ok(Some(r)) => r,
        _ => return not_found("container", &rec.container_id),
    };
    let (running, _) = reconcile(&conn, &state.children, &row);
    if !running {
        return super::err(StatusCode::CONFLICT, "conteneur non démarré");
    }
    let run = match exec_run_parts(&state, &row, &rec) {
        Ok(v) => v,
        Err(e) => return e,
    };
    // (argv, env) effectifs : OCI = tout dans argv, env vide.
    let (argv, env): ExecParts = match &run {
        ExecRun::Classic(p) => (p.0.clone(), p.1.clone()),
        ExecRun::Oci(a) => (a.clone(), vec![]),
    };
    let hijacked = parts
        .headers
        .get("upgrade")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.eq_ignore_ascii_case("tcp"))
        .unwrap_or(false);
    let detached = start_cfg.Detach.unwrap_or(false);
    // Marque running avant spawn (anti double-start).
    if let Ok(mut m) = state.execs.lock() {
        if let Some(r) = m.get_mut(&exec_id) {
            r.running = true;
        }
    }
    if hijacked {
        return exec_start_hijacked(state, exec_id, rec, argv, env, parts).await;
    }
    if detached {
        // OCI : `crun exec -d` détache côté runtime (pas de handle à suivre :
        // pas de reap possible, exit inconnu → inspect reste running jusqu'au
        // redémarrage ; documenté).
        let mut argv = argv;
        if matches!(&run, ExecRun::Oci(_)) {
            argv.insert(2, "-d".to_string());
        }
        let mut cmd = tokio::process::Command::new(&argv[0]);
        cmd.args(&argv[1..]);
        cmd.stdin(std::process::Stdio::null());
        cmd.stdout(std::process::Stdio::null());
        cmd.stderr(std::process::Stdio::null());
        for (k, v) in &env {
            cmd.env(k, v);
        }
        cmd.kill_on_drop(false);
        match cmd.spawn() {
            Ok(child) => {
                let pid = child.id();
                set_exec_pid(&state, &exec_id, pid);
                if let Ok(mut m) = state.exec_children.lock() {
                    m.insert(exec_id.clone(), child);
                }
                StatusCode::OK.into_response()
            }
            Err(e) => {
                mark_exec_done(&state, &exec_id, -1);
                super::err(StatusCode::INTERNAL_SERVER_ERROR, format!("spawn : {e}"))
            }
        }
    } else {
        // Synchrone : exécute et renvoie la sortie (raw si tty, multiplexé sinon).
        let mut cmd = tokio::process::Command::new(&argv[0]);
        cmd.args(&argv[1..]);
        cmd.stdin(std::process::Stdio::null());
        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());
        for (k, v) in &env {
            cmd.env(k, v);
        }
        match cmd.output().await {
            Ok(out) => {
                let code = out.status.code().unwrap_or(128);
                mark_exec_done(&state, &exec_id, code);
                let tty = rec.tty;
                let mut body = Vec::new();
                if tty {
                    body.extend_from_slice(&out.stdout);
                    body.extend_from_slice(&out.stderr);
                } else {
                    if !out.stdout.is_empty() {
                        body.extend_from_slice(&frame_mux(&out.stdout));
                    }
                    if !out.stderr.is_empty() {
                        let mut err_frame = frame_mux(&out.stderr);
                        err_frame[0] = 2;
                        body.extend_from_slice(&err_frame);
                    }
                }
                ([("content-type", "application/octet-stream")], body).into_response()
            }
            Err(e) => {
                mark_exec_done(&state, &exec_id, -1);
                super::err(StatusCode::INTERNAL_SERVER_ERROR, format!("exec : {e}"))
            }
        }
    }
}

/// Variante hijackée (SDK ContainerExecAttach) : 101 + pont pipes ↔ socket.
async fn exec_start_hijacked(
    state: Arc<AppState>,
    exec_id: String,
    rec: super::models::ExecRecord,
    argv: Vec<String>,
    env: Vec<(String, String)>,
    parts: axum::http::request::Parts,
) -> Response {
    let mut cmd = tokio::process::Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    cmd.stdin(std::process::Stdio::piped());
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    for (k, v) in &env {
        cmd.env(k, v);
    }
    cmd.kill_on_drop(false);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            mark_exec_done(&state, &exec_id, -1);
            return super::err(StatusCode::INTERNAL_SERVER_ERROR, format!("spawn : {e}"));
        }
    };
    let mut child_stdin = child.stdin.take();
    let mut child_stdout = child.stdout.take();
    let mut child_stderr = child.stderr.take();
    set_exec_pid(&state, &exec_id, child.id());
    if let Ok(mut m) = state.exec_children.lock() {
        m.insert(exec_id.clone(), child);
    }
    let req = axum::extract::Request::from_parts(parts, Body::empty());
    let on_upgrade = hyper::upgrade::on(req);
    let tty = rec.tty;
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let upgraded = match on_upgrade.await {
            Ok(u) => u,
            Err(e) => {
                tracing::warn!("exec upgrade: {e}");
                mark_exec_done(&state, &exec_id, -1);
                return;
            }
        };
        let (mut rd, mut wr) = tokio::io::split(hyper_util::rt::TokioIo::new(upgraded));
        let pump_out = async {
            let mut buf = vec![0u8; 32768];
            loop {
                let mut got = false;
                if let Some(o) = child_stdout.as_mut() {
                    match o.read(&mut buf).await {
                        Ok(0) => {}
                        Ok(n) => {
                            got = true;
                            let out = if tty {
                                buf[..n].to_vec()
                            } else {
                                frame_mux(&buf[..n])
                            };
                            if wr.write_all(&out).await.is_err() {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                if let Some(e) = child_stderr.as_mut() {
                    match e.read(&mut buf).await {
                        Ok(0) => {}
                        Ok(n) => {
                            got = true;
                            let out = if tty {
                                buf[..n].to_vec()
                            } else {
                                let mut f = frame_mux(&buf[..n]);
                                f[0] = 2;
                                f
                            };
                            if wr.write_all(&out).await.is_err() {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                if !got {
                    break; // pipes EOF → process fini (reap via inspect).
                }
            }
        };
        let pump_in = async {
            if let Some(si) = child_stdin.as_mut() {
                let mut buf = vec![0u8; 32768];
                loop {
                    match rd.read(&mut buf).await {
                        Ok(0) => break,
                        Ok(n) => {
                            if si.write_all(&buf[..n]).await.is_err() {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
            }
        };
        tokio::select! {
            _ = pump_out => {},
            _ = pump_in => {},
        }
        // Ferme l'écriture : le client reçoit EOF (sinon ReadAll pend).
        let _ = wr.shutdown().await;
        // NOTE verrous : ne jamais imbriquer exec_children→execs (deadlock).
        // On extrait le code, on relâche le garde, PUIS on marque.
        let code_opt =
            state
                .exec_children
                .lock()
                .ok()
                .and_then(|mut h| match h.get_mut(&exec_id) {
                    Some(child) => match child.try_wait() {
                        Ok(Some(status)) => {
                            h.remove(&exec_id);
                            Some(status.code().unwrap_or(128))
                        }
                        _ => None,
                    },
                    None => None,
                });
        if let Some(c) = code_opt {
            mark_exec_done(&state, &exec_id, c);
        }
    });
    hijack_response(tty)
}

fn set_exec_pid(state: &AppState, exec_id: &str, pid: Option<u32>) {
    if let Ok(mut m) = state.execs.lock() {
        if let Some(r) = m.get_mut(exec_id) {
            r.pid = pid;
        }
    }
}

fn mark_exec_done(state: &AppState, exec_id: &str, code: i32) {
    if let Ok(mut m) = state.execs.lock() {
        if let Some(r) = m.get_mut(exec_id) {
            r.running = false;
            r.exit_code = Some(code);
            r.pid = None;
        }
    }
    if let Ok(mut h) = state.exec_children.lock() {
        h.remove(exec_id);
        h.remove(&format!("{exec_id}:handle"));
    }
}

pub(crate) async fn exec_inspect(
    State(state): State<Arc<AppState>>,
    Path(exec_id): Path<String>,
) -> Response {
    let rec = match state
        .execs
        .lock()
        .ok()
        .and_then(|m| m.get(&exec_id).cloned())
    {
        Some(r) => r,
        None => return not_found("exec", &exec_id),
    };
    // Reap si terminé (sans verrou imbriqué : extrait puis marque).
    let mut running = rec.running;
    let mut code = rec.exit_code;
    let mut pid = rec.pid;
    if running {
        let reaped = state
            .exec_children
            .lock()
            .ok()
            .and_then(|mut h| match h.get_mut(&exec_id) {
                Some(child) => match child.try_wait() {
                    Ok(Some(status)) => {
                        h.remove(&exec_id);
                        Some(status.code().unwrap_or(128))
                    }
                    _ => None,
                },
                None => None,
            });
        if let Some(c) = reaped {
            mark_exec_done(&state, &exec_id, c);
            running = false;
            code = Some(c);
            pid = None;
        }
    }
    axum::Json(serde_json::json!({
        "ID": rec.id,
        "ContainerID": rec.container_id,
        "Running": running,
        "ExitCode": code.unwrap_or(0),
        "Pid": pid.unwrap_or(0),
    }))
    .into_response()
}
