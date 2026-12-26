//! Lifecycle Phase 3 : spawn détaché avec logs fichier, signaux, tail/follow.
//! Les process sont suivis par PID (nix) + handles tokio quand le démon les a spawnés.

use nix::sys::signal::{self, Signal};
use nix::unistd::Pid;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::process::Child;

/// Handles des process spawnés par CETTE instance du démon.
pub type ChildMap = Arc<Mutex<HashMap<String, Child>>>;

pub fn now_rfc3339() -> String {
    use time::format_description::well_known::Rfc3339;
    time::OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_else(|_| "0001-01-01T00:00:00Z".to_string())
}

pub fn log_path_for(root: &Path, id: &str) -> PathBuf {
    rudocker_core::container::container_dir(root, id).join("container.log")
}

/// FIFO stdin par conteneur (`<id>/stdin.fifo`). Le démon la tient ouverte en
/// O_RDWR (jamais d'EOF) ; `attach stdin=1` y écrit, le process y lit.
pub fn stdin_fifo_for(root: &Path, id: &str) -> PathBuf {
    rudocker_core::container::container_dir(root, id).join("stdin.fifo")
}

/// Crée la fifo si absente (ignore EEXIST).
pub fn ensure_stdin_fifo(root: &Path, id: &str) -> Result<PathBuf, String> {
    let fifo = stdin_fifo_for(root, id);
    if !fifo.exists() {
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::from_bits_truncate(0o600))
            .map_err(|e| format!("mkfifo : {e}"))?;
    }
    Ok(fifo)
}

/// Ouvre la fifo en O_RDWR (ne bloque jamais, même sans lecteur).
pub fn open_fifo_rw(fifo: &Path) -> Result<std::fs::File, String> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(fifo)
        .map_err(|e| format!("fifo {} : {e}", fifo.display()))
}

#[derive(Debug, Clone)]
pub struct SpawnSpec {
    /// Identifiant conteneur (cgroup, hostname).
    pub id: String,
    pub backend: String,
    pub rootfs: PathBuf,
    pub binds: Vec<(String, String)>,
    pub workdir: Option<String>,
    pub emulate_root: bool,
    pub user: String,
    pub limits: rudocker_runtime::native::NativeResources,
    pub env: Vec<(String, String)>,
    pub argv: Vec<String>,
}

/// Démarre le conteneur en détaché (stdout/stderr → log, append ; stdin ← fifo).
/// Retourne (pid, started_at RFC3339, writer fifo à conserver par le démon).
pub async fn spawn_detached(
    root: &Path,
    id: &str,
    spec: &SpawnSpec,
    children: &ChildMap,
) -> Result<(u32, String, std::fs::File), String> {
    let argv = build_backend_argv(root, spec)?;
    let log_path = log_path_for(root, id);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|e| format!("log {} : {e}", log_path.display()))?;
    let stdout = std::fs::File::try_clone(&file).map_err(|e| e.to_string())?;
    let fifo = ensure_stdin_fifo(root, id)?;
    let fifo_rw = open_fifo_rw(&fifo)?;
    let child_stdin =
        std::fs::File::try_clone(&fifo_rw).map_err(|e| format!("clone fifo : {e}"))?;
    let mut cmd = tokio::process::Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    cmd.stdin(std::process::Stdio::from(child_stdin));
    cmd.stdout(std::process::Stdio::from(stdout));
    cmd.stderr(std::process::Stdio::from(file));
    for (k, v) in &spec.env {
        cmd.env(k, v);
    }
    // Note Phase 3 : pas de setsid (les enfants partagent le groupe du démon ;
    // la daemonisation propre viendra avec les restart policies en Phase 4).
    cmd.kill_on_drop(false);
    let child = cmd
        .spawn()
        .map_err(|e| format!("spawn {} : {e}", argv[0]))?;
    let pid = child
        .id()
        .ok_or_else(|| "pid inconnu après spawn".to_string())?;
    let started = now_rfc3339();
    children
        .lock()
        .map_err(|e| format!("verrou children : {e}"))?
        .insert(id.to_string(), child);
    Ok((pid, started, fifo_rw))
}

pub(crate) fn build_backend_argv(root: &Path, spec: &SpawnSpec) -> Result<Vec<String>, String> {
    if spec.backend == "proot" {
        let bin = rudocker_runtime::proot::find_proot(root)
            .ok_or_else(|| "proot introuvable : `rudocker setup --install-proot`".to_string())?;
        let opts = rudocker_runtime::proot::ProotOptions {
            binds: spec.binds.clone(),
            workdir: spec.workdir.clone(),
            emulate_root: spec.emulate_root,
            env: vec![],
        };
        Ok(rudocker_runtime::proot::build_argv(
            &bin,
            &spec.rootfs,
            &opts,
            &spec.argv,
        ))
    } else if spec.backend == "bwrap" {
        let bin =
            rudocker_runtime::bwrap::find_bwrap().ok_or_else(|| "bwrap introuvable".to_string())?;
        let opts = rudocker_runtime::bwrap::BwrapOptions {
            binds: spec.binds.clone(),
            workdir: spec.workdir.clone(),
            env: vec![],
        };
        Ok(rudocker_runtime::bwrap::build_argv(
            &bin,
            &spec.rootfs,
            &opts,
            &spec.argv,
        ))
    } else if spec.backend == "direct" {
        let exe = std::env::current_exe().map_err(|e| format!("exe courant : {e}"))?;
        let opts = rudocker_runtime::direct::DirectOptions {
            binds: spec.binds.clone(),
            workdir: spec.workdir.clone(),
            env: spec.env.clone(),
            user: spec.user.clone(),
            hostname: spec.id.clone(),
        };
        rudocker_runtime::direct::helper_argv(&exe, &spec.rootfs, &opts, &spec.argv)
    } else if spec.backend == "native" {
        let tier = rudocker_runtime::tier::detect(root).selected;
        if tier < rudocker_runtime::Tier::UserNs {
            return Err(format!(
                "backend native indisponible (palier actuel : {tier})"
            ));
        }
        let exe = std::env::current_exe().map_err(|e| format!("exe courant : {e}"))?;
        let opts = rudocker_runtime::native::NativeOptions {
            rootfs: spec.rootfs.clone(),
            cmd: spec.argv.clone(),
            env: spec.env.clone(),
            workdir: spec.workdir.clone(),
            hostname: spec.id.clone(),
            binds: spec.binds.clone(),
            user: spec.user.clone(),
            tier,
            id: spec.id.clone(),
            resources: spec.limits.clone(),
            no_new_privs: true,
            readonly_rootfs: false,
        };
        rudocker_runtime::native::helper_argv(&exe, &opts)
    } else {
        Err(format!(
            "backend '{}' non supporté (proot|bwrap|direct|native)",
            spec.backend
        ))
    }
}

/// Parse `user` Docker ("", "root", "0", "1000", "1000:1000") → (uid, gid).
pub fn parse_user(user: &str) -> (u32, u32) {
    let user = user.trim();
    if user.is_empty() || user == "root" {
        return (0, 0);
    }
    let (u, g) = match user.split_once(':') {
        Some((a, b)) => (a, b),
        None => (user, user),
    };
    let uid = if u == "root" {
        0
    } else {
        u.parse().unwrap_or(0)
    };
    let gid = if g == "root" || g.is_empty() {
        uid
    } else {
        g.parse().unwrap_or(uid)
    };
    (uid, gid)
}

/// Spec OCI pour un démarrage détaché (bundle symlinké sur ROOT, overlay si dispo).
#[derive(Debug, Clone)]
pub struct OciRunSpec {
    pub bin: PathBuf,
    pub container_dir: PathBuf,
    pub rootfs: PathBuf,
    pub cgroup_path: String,
    pub opts: rudocker_runtime::oci::OciOptions,
}

/// Démarrage OCI détaché : bundle → `create` (stdio redirigés) → `start` → pid.
/// Tente overlay (upperdir CoW), repli copie/symlink. Retourne (pid, started, writer fifo).
pub async fn spawn_oci_detached(
    root: &Path,
    id: &str,
    run: &OciRunSpec,
    _children: &ChildMap,
) -> Result<OciStarted, String> {
    use rudocker_runtime::oci;
    let container_dir = &run.container_dir;
    // Bundle : overlay CoW si dispo, sinon symlink ROOT (prepare_bundle).
    // Nettoie un résidu d'échec antérieur côté runtime.
    if oci::bundle_dir(container_dir).exists() {
        let _ = oci::delete(&run.bin, id, true).await;
    }
    // Contrôleurs cgroup requis par les resources : active best-effort puis
    // ÉLAGUE la spec aux contrôleurs réellement utilisables (sinon `create`
    // échoue, ex. `memory` indisponible dans ce domaine threaded).
    let mut opts = run.opts.clone();
    {
        let mut want = vec![];
        if opts.memory_limit.is_some()
            || opts.memory_reservation.is_some()
            || opts.memory_swap.is_some()
        {
            want.push("memory");
        }
        if opts.cpu_quota.is_some() || opts.cpu_period.is_some() || opts.cpu_shares.is_some() {
            want.push("cpu");
        }
        if opts.pids_limit.is_some() {
            want.push("pids");
        }
        if !want.is_empty() {
            let usable = oci::ensure_controllers(&want);
            let has = |c: &str| usable.iter().any(|u| u == c);
            if !has("memory")
                && (opts.memory_limit.is_some()
                    || opts.memory_reservation.is_some()
                    || opts.memory_swap.is_some())
            {
                tracing::warn!("{id} : limites mémoire ignorées (contrôleur indisponible)");
                opts.memory_limit = None;
                opts.memory_reservation = None;
                opts.memory_swap = None;
            }
            if !has("cpu")
                && (opts.cpu_quota.is_some()
                    || opts.cpu_period.is_some()
                    || opts.cpu_shares.is_some())
            {
                tracing::warn!("{id} : limites cpu ignorées (contrôleur indisponible)");
                opts.cpu_quota = None;
                opts.cpu_period = None;
                opts.cpu_shares = None;
            }
            if !has("pids") && opts.pids_limit.is_some() {
                tracing::warn!("{id} : limite pids ignorée (contrôleur indisponible)");
                opts.pids_limit = None;
            }
        }
    }
    let (bundle, tried_overlay) =
        oci::prepare_bundle(container_dir, &run.rootfs, &run.cgroup_path, &opts, id)
            .map_err(|e| e.to_string())?;
    // stdio : fifo stdin + log append.
    let fifo = ensure_stdin_fifo(root, id)?;
    let fifo_rw = open_fifo_rw(&fifo)?;
    let child_stdin =
        std::fs::File::try_clone(&fifo_rw).map_err(|e| format!("clone fifo : {e}"))?;
    let log_path = log_path_for(root, id);
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|e| format!("log {} : {e}", log_path.display()))?;
    let logout = std::fs::File::try_clone(&log).map_err(|e| e.to_string())?;
    // `create` hérite des stdio (bloque jusqu'au setup, puis rend la main).
    let bundle_s = bundle.to_string_lossy().to_string();
    let status = tokio::process::Command::new(&run.bin)
        .args([
            "--cgroup-manager=cgroupfs",
            "create",
            "--bundle",
            &bundle_s,
            "--no-pivot",
            id,
        ])
        .stdin(std::process::Stdio::from(child_stdin))
        .stdout(std::process::Stdio::from(logout))
        .stderr(std::process::Stdio::from(log))
        .status()
        .await
        .map_err(|e| format!("{} create : {e}", run.bin.display()))?;
    if !status.success() {
        // Repli overlay : si on le tentait, réessaie en symlink plain.
        if tried_overlay {
            tracing::warn!("{id} : overlay refusé par le runtime, repli symlink ROOT");
            let _ = oci::delete(&run.bin, id, true).await;
            oci::fallback_plain(container_dir, &run.rootfs, &run.cgroup_path, &opts, id)
                .map_err(|e| e.to_string())?;
            return spawn_oci_created(root, id, run, fifo_rw).await;
        }
        let _ = oci::delete(&run.bin, id, true).await;
        return Err(format!("{} create : exit {}", run.bin.display(), status));
    }
    // Suite commune : start + pid.
    spawn_oci_created(root, id, run, fifo_rw).await
}

/// Résultat d'un démarrage OCI : tournant (suivi PID) ou déjà terminé
/// (process fugace type installer/one-shot : code inconnu, voir logs).
pub enum OciStarted {
    Running {
        pid: u32,
        started: String,
        writer: std::fs::File,
    },
    ExitedEarly,
}
/// Suite après un `create` réussi : start + pid.
async fn spawn_oci_created(
    _root: &Path,
    id: &str,
    run: &OciRunSpec,
    fifo_rw: std::fs::File,
) -> Result<OciStarted, String> {
    use rudocker_runtime::oci;
    oci::start(&run.bin, id)
        .await
        .map_err(|e| format!("{} start : {e}", e))?;
    // Le process peut être fugace (déjà terminé) : sonde jusqu'à 1 s.
    for _ in 0..5 {
        let (pid, status) = oci::state_pid(&run.bin, id)
            .await
            .map_err(|e| format!("{} state : {e}", e))?;
        if pid != 0 {
            // Pas de handle long-terme (`create` a rendu la main) : suivi par PID.
            return Ok(OciStarted::Running {
                pid,
                started: now_rfc3339(),
                writer: fifo_rw,
            });
        }
        if status == "stopped" {
            let _ = oci::delete(&run.bin, id, true).await;
            return Ok(OciStarted::ExitedEarly);
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    // Toujours pas de PID mais pas "stopped" : réessaie une dernière lecture.
    let (pid, status) = oci::state_pid(&run.bin, id)
        .await
        .map_err(|e| format!("{} state : {e}", e))?;
    if pid != 0 {
        return Ok(OciStarted::Running {
            pid,
            started: now_rfc3339(),
            writer: fifo_rw,
        });
    }
    if status == "stopped" {
        let _ = oci::delete(&run.bin, id, true).await;
        return Ok(OciStarted::ExitedEarly);
    }
    Err("pid init nul après start (état runtime inconnu)".to_string())
}

/// Suppression côté runtime (best-effort, après kill/stop).
pub async fn oci_delete(bin: &Path, id: &str) {
    use rudocker_runtime::oci;
    let _ = oci::delete(bin, id, true).await;
}

/// True si le PID existe ET n'est pas zombie (kill 0, EPERM compte comme vivant).
/// Les zombies comptent comme morts (sinon stop attendrait la grâce complète).
pub fn is_alive(pid: u32) -> bool {
    let pid_obj = Pid::from_raw(pid as i32);
    let exists = match signal::kill(pid_obj, None) {
        Ok(()) => true,
        Err(nix::errno::Errno::EPERM) => true,
        Err(_) => return false,
    };
    exists && !is_zombie(pid)
}

/// État zombie via /proc/<pid>/stat (champ après le dernier ')').
fn is_zombie(pid: u32) -> bool {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    stat.rfind(')')
        .and_then(|p| stat[p + 1..].split_whitespace().next())
        .is_some_and(|s| s == "Z")
}

/// Récolte le process si terminé (handle connu). Retourne Some(code) si fini.
/// Convention Docker : 128+signal si tué par signal (143=TERM, 137=KILL).
pub fn reap_if_exited(children: &ChildMap, id: &str) -> Option<i32> {
    let mut map = children.lock().ok()?;
    let child = map.get_mut(id)?;
    match child.try_wait() {
        Ok(Some(status)) => {
            map.remove(id);
            let code = match status.code() {
                Some(c) => c,
                None => {
                    use std::os::unix::process::ExitStatusExt;
                    status.signal().map(|s| 128 + s).unwrap_or(128)
                }
            };
            Some(code)
        }
        _ => None,
    }
}

pub fn parse_signal(name: &str) -> Signal {
    match name.to_uppercase().as_str() {
        "SIGTERM" | "TERM" => Signal::SIGTERM,
        "SIGINT" | "INT" => Signal::SIGINT,
        "SIGABRT" | "ABRT" => Signal::SIGABRT,
        "SIGHUP" | "HUP" => Signal::SIGHUP,
        "SIGQUIT" | "QUIT" => Signal::SIGQUIT,
        _ => Signal::SIGKILL,
    }
}

fn send(pid: u32, sig: Signal) {
    let _ = signal::kill(Pid::from_raw(pid as i32), sig);
}

/// Stop gracieux : SIGTERM, attente `grace_secs` (t<0 → 30 s, écart documenté
/// vs Docker t=-1 infini), puis SIGKILL + 5 s. Retourne true si mort.
pub async fn stop_gracefully(pid: u32, timeout_secs: i64) -> bool {
    let grace = if timeout_secs < 0 {
        30
    } else {
        timeout_secs.clamp(0, 120) as u64
    };
    send(pid, Signal::SIGTERM);
    for _ in 0..grace * 10 {
        if !is_alive(pid) {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    send(pid, Signal::SIGKILL);
    for _ in 0..50 {
        if !is_alive(pid) {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    !is_alive(pid)
}

/// Lit les N dernières lignes du log ("all" ou absent = tout).
pub fn read_tail(log_path: &Path, tail: &str) -> Result<String, String> {
    let data = std::fs::read(log_path).map_err(|e| format!("log : {e}"))?;
    let text = String::from_utf8_lossy(&data);
    if tail == "all" {
        return Ok(text.into_owned());
    }
    let n: usize = tail.parse().unwrap_or(usize::MAX);
    if n == usize::MAX {
        return Ok(text.into_owned());
    }
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(n);
    Ok(lines[start..].join("\n") + if lines[start..].is_empty() { "" } else { "\n" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_n_lines() {
        let dir = std::env::temp_dir().join(format!("rudocker-logtest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("l.log");
        std::fs::write(&f, "a\nb\nc\nd\n").unwrap();
        assert_eq!(read_tail(&f, "2").unwrap(), "c\nd\n");
        assert_eq!(read_tail(&f, "all").unwrap(), "a\nb\nc\nd\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn signals_parsed() {
        assert_eq!(parse_signal("SIGTERM"), Signal::SIGTERM);
        assert_eq!(parse_signal("nimporte"), Signal::SIGKILL);
    }

    #[test]
    fn user_parsed() {
        assert_eq!(parse_user(""), (0, 0));
        assert_eq!(parse_user("root"), (0, 0));
        assert_eq!(parse_user("0"), (0, 0));
        assert_eq!(parse_user("1000"), (1000, 1000));
        assert_eq!(parse_user("1000:100"), (1000, 100));
    }

    #[test]
    fn tree_includes_self() {
        let me = std::process::id();
        let tree = process_tree(me);
        assert!(tree.iter().any(|p| p.pid == me));
    }
}

// ---------------------------------------------------------------------------
// Stats /proc Phase 4 : agrégation sur l'arbre du process conteneur.
// Limites documentées : pas de cgroup par conteneur → CPU = somme utime+stime
// de l'arbre, mémoire = somme RSS, réseau/blkio = 0 (réseau partagé hôte).
// ---------------------------------------------------------------------------

/// Un process de l'arbre (depuis /proc/<pid>/stat).
#[derive(Debug, Clone, Default)]
pub struct ProcInfo {
    pub pid: u32,
    pub ppid: u32,
    pub utime_ticks: u64,
    pub stime_ticks: u64,
    pub rss_pages: u64,
}

fn parse_stat(pid: u32) -> Option<ProcInfo> {
    let data = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after = data.rfind(')')?;
    let fields: Vec<&str> = data[after + 1..].split_whitespace().collect();
    // champs après comm : state(1) ppid(2) ... utime(12) stime(13) ... rss(22) (0-based ici).
    if fields.len() < 22 {
        return None;
    }
    Some(ProcInfo {
        pid,
        ppid: fields[1].parse().unwrap_or(0),
        utime_ticks: fields[11].parse().unwrap_or(0),
        stime_ticks: fields[12].parse().unwrap_or(0),
        rss_pages: fields[21].parse().unwrap_or(0),
    })
}

/// Arbre complet sous `root_pid` (BFS sur ppid, lui inclus).
pub fn process_tree(root_pid: u32) -> Vec<ProcInfo> {
    let mut by_ppid: std::collections::HashMap<u32, Vec<u32>> = std::collections::HashMap::new();
    let mut infos: std::collections::HashMap<u32, ProcInfo> = std::collections::HashMap::new();
    if let Ok(entries) = std::fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if let Ok(pid) = name.parse::<u32>() {
                if let Some(info) = parse_stat(pid) {
                    by_ppid.entry(info.ppid).or_default().push(pid);
                    infos.insert(pid, info);
                }
            }
        }
    }
    let mut out = Vec::new();
    let mut stack = vec![root_pid];
    while let Some(pid) = stack.pop() {
        if let Some(info) = infos.remove(&pid) {
            out.push(info);
        }
        if let Some(kids) = by_ppid.remove(&pid) {
            stack.extend(kids);
        }
    }
    out
}

/// Somme CPU système (ticks) depuis /proc/stat.
pub fn system_cpu_ticks() -> u64 {
    std::fs::read_to_string("/proc/stat")
        .ok()
        .and_then(|s| {
            s.lines().next().and_then(|l| {
                let mut sum = 0u64;
                let mut any = false;
                for field in l.split_whitespace().skip(1) {
                    if let Ok(v) = field.parse::<u64>() {
                        sum += v;
                        any = true;
                    }
                }
                any.then_some(sum)
            })
        })
        .unwrap_or(0)
}

pub fn page_size() -> u64 {
    4096
}

#[derive(Debug, Clone, Default)]
pub struct TreeSample {
    pub cpu_ticks: u64,
    pub mem_bytes: u64,
    pub system_ticks: u64,
}

/// Échantillon instantané de l'arbre sous `root_pid`.
pub fn sample_tree(root_pid: u32) -> TreeSample {
    let tree = process_tree(root_pid);
    let cpu_ticks = tree.iter().map(|p| p.utime_ticks + p.stime_ticks).sum();
    let mem_bytes = tree.iter().map(|p| p.rss_pages * page_size()).sum();
    TreeSample {
        cpu_ticks,
        mem_bytes,
        system_ticks: system_cpu_ticks(),
    }
}
