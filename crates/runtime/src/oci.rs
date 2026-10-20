//! Backend OCI rootless Phase 6 : crun (préféré), youki, runc.
//! Bundle `<containers>/<id>/bundle/{config.json,rootfs}`.
//! Namespaces : pid/mount/uts/ipc/user (NET = hôte partagé, documenté).
//! cgroupsPath relatif `rudocker/<id>` + resources (mémoire/cpu/pids).
//! Overlay upperdir tenté si supporté, repli copie sinon.
//! Seccomp : non géré (profil par arch à venir) ; noNewPrivileges actif.

use serde_json::json;
use std::path::{Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum OciError {
    #[error("binaire introuvable ({0})")]
    NotFound(String),
    #[error("io: {0}")]
    Io(String),
    #[error("crun/runc: {0}")]
    Runtime(String),
}

impl From<std::io::Error> for OciError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e.to_string())
    }
}

pub const OCI_VERSION: &str = "1.0.2";

/// Préférence : crun > youki > runc.
pub fn find_oci_runtime() -> Option<(PathBuf, String)> {
    for name in ["crun", "youki", "runc"] {
        if let Some(p) = find_named(name) {
            return Some((p, name.to_string()));
        }
    }
    None
}

pub fn find_named(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths).find_map(|dir| {
            let p = dir.join(name);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(md) = std::fs::metadata(&p) {
                    if md.permissions().mode() & 0o111 != 0 {
                        return Some(p);
                    }
                }
                None
            }
            #[cfg(not(unix))]
            {
                if p.is_file() {
                    return Some(p);
                }
                None
            }
        })
    })
}

/// Plage subuid/subgid de l'utilisateur courant (/etc/subuid), si déléguée.
fn delegated_range(path: &str, uid: u32) -> Option<(u32, u32)> {
    let data = std::fs::read_to_string(path).ok()?;
    for line in data.lines() {
        let mut parts = line.split(':');
        let name = parts.next()?;
        let start: u32 = parts.next()?.parse().ok()?;
        let count: u32 = parts.next()?.parse().ok()?;
        let me = uid.to_string();
        // Format `login:start:count` ; accepte le login ou l'uid numérique.
        if count > 0 && (name == me || username_matches(name)) {
            return Some((start, count));
        }
    }
    None
}

fn username_matches(name: &str) -> bool {
    std::env::var("USER").map(|u| u == name).unwrap_or(false)
        || std::env::var("LOGNAME").map(|u| u == name).unwrap_or(false)
}

pub fn subuid_range() -> Option<(u32, u32)> {
    delegated_range("/etc/subuid", current_uid())
}

pub fn subgid_range() -> Option<(u32, u32)> {
    delegated_range("/etc/subgid", current_gid())
}

#[cfg(unix)]
fn current_uid() -> u32 {
    // rustix non requis : lecture via libc ? On utilise id via env/process.
    // Valeur sûre : euid du process via /proc/self/status.
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines().find_map(|l| {
                if let Some(rest) = l.strip_prefix("Uid:") {
                    rest.split_whitespace().next()?.parse::<u32>().ok()
                } else {
                    None
                }
            })
        })
        .unwrap_or(0)
}

#[cfg(not(unix))]
fn current_uid() -> u32 {
    0
}

#[cfg(unix)]
fn current_gid() -> u32 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines().find_map(|l| {
                if let Some(rest) = l.strip_prefix("Gid:") {
                    rest.split_whitespace().next()?.parse::<u32>().ok()
                } else {
                    None
                }
            })
        })
        .unwrap_or(0)
}

#[cfg(not(unix))]
fn current_gid() -> u32 {
    0
}

/// Overlayfs dispo (même test que doctor) ?
pub fn overlay_available() -> bool {
    std::fs::read_to_string("/proc/filesystems")
        .map(|s| s.lines().any(|l| l.contains("overlay")))
        .unwrap_or(false)
}

// ---------------------------------------------------------------- spec

#[derive(Debug, Clone, Default)]
pub struct OciOptions {
    pub hostname: String,
    pub args: Vec<String>,
    pub env: Vec<String>,
    pub workdir: String,
    pub uid: u32,
    pub gid: u32,
    pub binds: Vec<(String, String)>,
    /// (destination, options "a,b,c").
    pub tmpfs: Vec<(String, String)>,
    pub readonly_rootfs: bool,
    pub no_new_privs: bool,
    pub memory_limit: Option<i64>,
    pub memory_reservation: Option<i64>,
    pub memory_swap: Option<i64>,
    pub cpu_quota: Option<i64>,
    pub cpu_period: Option<u64>,
    pub cpu_shares: Option<u64>,
    pub pids_limit: Option<i64>,
}

fn default_capabilities() -> serde_json::Value {
    // Proche des défauts Docker, sans les plus sensibles.
    let caps = [
        "CAP_CHOWN",
        "CAP_DAC_OVERRIDE",
        "CAP_FSETID",
        "CAP_FOWNER",
        "CAP_MKNOD",
        "CAP_NET_RAW",
        "CAP_SETGID",
        "CAP_SETUID",
        "CAP_SETFCAP",
        "CAP_SETPCAP",
        "CAP_NET_BIND_SERVICE",
        "CAP_SYS_CHROOT",
        "CAP_KILL",
        "CAP_AUDIT_WRITE",
    ];
    json!({
        "bounding": caps, "effective": caps, "permitted": caps,
        "inheritable": caps, "ambient": [],
    })
}

/// Construit le config.json OCI. `overlay` = montée overlay sur / avec rootfs squelette.
pub fn build_config(
    opts: &OciOptions,
    cgroup_path: &str,
    overlay: Option<&OverlaySpec>,
) -> serde_json::Value {
    let cwd = if opts.workdir.is_empty() {
        "/"
    } else {
        opts.workdir.as_str()
    };
    let mut mounts = vec![
        json!({"destination": "/proc", "type": "proc", "source": "proc"}),
        json!({"destination": "/dev", "type": "tmpfs", "source": "tmpfs",
               "options": ["nosuid", "strictatime", "mode=755", "size=65536k"]}),
        json!({"destination": "/dev/pts", "type": "devpts", "source": "devpts",
               "options": ["nosuid", "noexec", "newinstance", "ptmxmode=0666", "mode=0620"]}),
        json!({"destination": "/dev/shm", "type": "tmpfs", "source": "shm",
               "options": ["nosuid", "noexec", "nodev", "mode=1777", "size=65536k"]}),
        json!({"destination": "/sys", "type": "sysfs", "source": "sysfs",
               "options": ["nosuid", "noexec", "nodev", "ro"]}),
        json!({"destination": "/sys/fs/cgroup", "type": "cgroup", "source": "cgroup",
               "options": ["nosuid", "noexec", "nodev", "relatime", "rw"]}),
    ];
    if let Some(ov) = overlay {
        mounts.push(json!({
            "destination": "/",
            "type": "overlay",
            "source": "overlay",
            "options": [format!("lowerdir={}", ov.lower), format!("upperdir={}", ov.upper), format!("workdir={}", ov.work)],
        }));
    }
    for (h, c) in &opts.binds {
        mounts.push(json!({
            "destination": c, "type": "bind", "source": h, "options": ["rbind", "rw"],
        }));
    }
    for (dest, options) in &opts.tmpfs {
        let opts_list: Vec<&str> = options.split(',').collect();
        mounts.push(
            json!({"destination": dest, "type": "tmpfs", "source": "tmpfs", "options": opts_list}),
        );
    }
    let mut resources = json!({});
    if let Some(m) = opts.memory_limit.filter(|v| *v > 0) {
        resources["memory"]["limit"] = json!(m);
    }
    if let Some(m) = opts.memory_reservation.filter(|v| *v > 0) {
        resources["memory"]["reservation"] = json!(m);
    }
    if let Some(m) = opts.memory_swap.filter(|v| *v > 0) {
        resources["memory"]["swap"] = json!(m);
    }
    if let Some(q) = opts.cpu_quota.filter(|v| *v > 0) {
        resources["cpu"]["quota"] = json!(q);
    }
    if let Some(p) = opts.cpu_period.filter(|v| *v > 0) {
        resources["cpu"]["period"] = json!(p);
    }
    if let Some(s) = opts.cpu_shares.filter(|v| *v > 0) {
        resources["cpu"]["shares"] = json!(s);
    }
    if let Some(p) = opts.pids_limit.filter(|v| *v > 0) {
        resources["pids"]["limit"] = json!(p);
    }
    let (uid_maps, gid_maps) = id_mappings(opts.uid, opts.gid);
    json!({
        "ociVersion": OCI_VERSION,
        "process": {
            "terminal": false,
            "user": {"uid": opts.uid, "gid": opts.gid},
            "args": opts.args,
            "env": opts.env,
            "cwd": cwd,
            "capabilities": default_capabilities(),
            "noNewPrivileges": opts.no_new_privs,
        },
        "root": {"path": "rootfs", "readonly": opts.readonly_rootfs},
        "hostname": opts.hostname,
        "mounts": mounts,
        "linux": {
            "namespaces": [
                {"type": "pid"}, {"type": "ipc"}, {"type": "uts"},
                {"type": "mount"}, {"type": "user"},
            ],
            "uidMappings": uid_maps,
            "gidMappings": gid_maps,
            "cgroupsPath": cgroup_path,
            "resources": resources,
            "maskedPaths": ["/proc/acpi", "/proc/kcore", "/proc/keys", "/proc/latency_stats",
                "/proc/timer_list", "/proc/timer_stats", "/proc/sched_debug",
                "/sys/firmware", "/proc/scsi"],
            "readonlyPaths": ["/proc/asound", "/proc/bus", "/proc/fs", "/proc/irq",
                "/proc/sys", "/proc/sysrq-trigger"],
        },
        "annotations": {"com.rudocker.backend": "oci"},
    })
}

fn id_mappings(req_uid: u32, req_gid: u32) -> (serde_json::Value, serde_json::Value) {
    // Gamme subuid complète si déléguée ET helpers setuid présents
    // (sinon le kernel n'accepte qu'une ligne sur l'euid).
    if helpers_setuid() {
        if let (Some((u_start, u_count)), Some((g_start, g_count))) =
            (subuid_range(), subgid_range())
        {
            let n = u_count.min(g_count).min(65536);
            return (
                json!([{"containerID": 0, "hostID": u_start, "size": n}]),
                json!([{"containerID": 0, "hostID": g_start, "size": n}]),
            );
        }
    }
    // Repli : une seule ligne sur l'euid (root mappé, ou l'uid demandé).
    // Dégradé documenté : l'autre extrémité devient nobody.
    let euid = current_uid();
    let egid = current_gid();
    let cuid = if req_uid == 0 { 0 } else { req_uid };
    let cgid = if req_gid == 0 { 0 } else { req_gid };
    (
        json!([{"containerID": cuid, "hostID": euid, "size": 1}]),
        json!([{"containerID": cgid, "hostID": egid, "size": 1}]),
    )
}

/// newuidmap/newgidmap présents ET setuid (sinon gammes subuid inutilisables
/// en écriture directe ; crun n'invoque pas les helpers lui-même).
fn helpers_setuid() -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ["newuidmap", "newgidmap"].iter().all(|name| {
            std::env::var_os("PATH")
                .map(|paths| {
                    std::env::split_paths(&paths).any(|dir| {
                        let p = dir.join(name);
                        std::fs::metadata(&p)
                            .map(|m| m.permissions().mode() & 0o4000 != 0)
                            .unwrap_or(false)
                    })
                })
                .unwrap_or(false)
        })
    }
    #[cfg(not(unix))]
    {
        false
    }
}

#[derive(Debug, Clone)]
pub struct OverlaySpec {
    pub lower: String,
    pub upper: String,
    pub work: String,
}

pub fn bundle_dir(container_dir: &Path) -> PathBuf {
    container_dir.join("bundle")
}

/// Scope cgroup propre (/proc/self/cgroup), ex. `/user.slice/.../X.scope`.
fn own_scope_dir() -> Option<PathBuf> {
    let data = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let line = data.lines().next()?;
    let (_, path) = line.rsplit_once(':')?;
    let path = path.trim();
    if path.is_empty() {
        return None;
    }
    Some(PathBuf::from(format!("/sys/fs/cgroup{path}")))
}

/// Contrôleurs utilisables par nos conteneurs = activés dans le subtree_control
/// du scope parent (ex. `cpuset cpu pids` ; `memory` absent ici → limites mémoire
/// dégradées, documenté).
pub fn usable_controllers() -> Vec<String> {
    own_scope_dir()
        .and_then(|d| std::fs::read_to_string(d.join("cgroup.subtree_control")).ok())
        .map(|s| {
            s.split_whitespace()
                .map(|c| c.trim_start_matches(['+', '-']).to_string())
                .collect()
        })
        .unwrap_or_default()
}

/// Active (best-effort, un par un) les contrôleurs requis dans notre scope.
/// Retourne les contrôleurs effectivement utilisables après tentative.
/// Échec typique : `memory` dans un domaine threaded sans délégation (EOPNOTSUPP).
pub fn ensure_controllers(want: &[&str]) -> Vec<String> {
    if let Some(scope) = own_scope_dir() {
        for w in want {
            let ctl = scope.join("cgroup.subtree_control");
            let _ = std::fs::write(&ctl, format!("+{w}"));
        }
    }
    usable_controllers()
}

/// Chemin cgroup absolu sous notre propre scope délégué (ex.
/// `/user.slice/.../user@1000.service/kitty-1.scope/rudocker-<id>`).
/// Repli : relatif `rudocker/<id>` (peut échouer sans délégation).
pub fn default_cgroup_path(id: &str) -> String {
    if let Ok(data) = std::fs::read_to_string("/proc/self/cgroup") {
        if let Some(line) = data.lines().next() {
            if let Some((_, path)) = line.rsplit_once(':') {
                let path = path.trim();
                if !path.is_empty() {
                    return format!("{path}/rudocker-{id}");
                }
            }
        }
    }
    format!("rudocker/{id}")
}

/// Prépare le bundle : spec + rootfs (overlay CoW si dispo, sinon symlink ROOT).
/// Nettoie un bundle précédent. Retourne (bundle, overlay_tenté).
/// En cas d'échec runtime avec overlay, le caller appelle `fallback_plain` et réessaie.
pub fn prepare_bundle(
    container_dir: &Path,
    rootfs_src: &Path,
    cgroup_path: &str,
    opts: &OciOptions,
    id: &str,
) -> Result<(PathBuf, bool), OciError> {
    let bundle = bundle_dir(container_dir);
    if bundle.exists() {
        std::fs::remove_dir_all(&bundle)?;
    }
    if overlay_available() {
        let upper = container_dir.join("upper");
        let work = container_dir.join("work");
        std::fs::create_dir_all(&upper)?;
        std::fs::create_dir_all(&work)?;
        std::fs::create_dir_all(bundle.join("rootfs"))?;
        let mut spec = build_config(opts, cgroup_path, None);
        // Overlay monté sur / (lower = ROOT partagé, upper CoW).
        if let Some(mounts) = spec.get_mut("mounts").and_then(|m| m.as_array_mut()) {
            mounts.push(serde_json::json!({
                "destination": "/", "type": "overlay", "source": "overlay",
                "options": [
                    format!("lowerdir={}", rootfs_src.display()),
                    format!("upperdir={}", upper.display()),
                    format!("workdir={}", work.display()),
                ],
            }));
        }
        if let Some(obj) = spec.as_object_mut() {
            obj.insert(
                "annotations".to_string(),
                serde_json::json!({"com.rudocker.id": id}),
            );
        }
        write_bundle(container_dir, &spec, true)?;
        return Ok((bundle, true));
    }
    fallback_plain(container_dir, rootfs_src, cgroup_path, opts, id)?;
    Ok((bundle_dir(container_dir), false))
}

/// Repli sans overlay : bundle/rootfs = symlink vers ROOT (zéro copie ;
/// l'isolation vient du ROOT par conteneur créé à `create`).
pub fn fallback_plain(
    container_dir: &Path,
    rootfs_src: &Path,
    cgroup_path: &str,
    opts: &OciOptions,
    id: &str,
) -> Result<PathBuf, OciError> {
    let bundle = bundle_dir(container_dir);
    if bundle.exists() {
        std::fs::remove_dir_all(&bundle)?;
    }
    if !rootfs_src.is_dir() {
        return Err(OciError::Io(format!(
            "rootfs source absent : {}",
            rootfs_src.display()
        )));
    }
    std::fs::create_dir_all(&bundle)?;
    // Symlink bundle/rootfs → ROOT du conteneur (layout fixe, zéro copie ;
    // l'isolation vient du ROOT par conteneur créé à `create`).
    let link = bundle.join("rootfs");
    #[cfg(unix)]
    std::os::unix::fs::symlink("../ROOT", &link).map_err(OciError::from)?;
    let mut spec = build_config(opts, cgroup_path, None);
    if let Some(obj) = spec.as_object_mut() {
        obj.insert(
            "annotations".to_string(),
            serde_json::json!({"com.rudocker.id": id}),
        );
    }
    write_bundle(container_dir, &spec, false)?;
    Ok(bundle)
}

/// Écrit bundle/{config.json} (+ rootfs squelette si overlay).
/// Retourne le chemin du bundle.
pub fn write_bundle(
    container_dir: &Path,
    spec: &serde_json::Value,
    with_empty_rootfs: bool,
) -> Result<PathBuf, OciError> {
    let bundle = bundle_dir(container_dir);
    std::fs::create_dir_all(&bundle)?;
    let text =
        serde_json::to_string_pretty(spec).map_err(|e| OciError::Io(format!("spec JSON : {e}")))?;
    std::fs::write(bundle.join("config.json"), text).map_err(OciError::from)?;
    if with_empty_rootfs {
        std::fs::create_dir_all(bundle.join("rootfs"))?;
    }
    Ok(bundle)
}

// ---------------------------------------------------------------- driver

async fn run_cmd(bin: &Path, args: &[&str]) -> Result<String, OciError> {
    let out = tokio::process::Command::new(bin)
        .args(args)
        .output()
        .await
        .map_err(OciError::from)?;
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if !out.status.success() {
        let tail: String = stderr.lines().last().unwrap_or("échec runtime").to_string();
        return Err(OciError::Runtime(format!(
            "{} {} : {tail}",
            bin.display(),
            args.join(" ")
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

/// `run` avant-plan (CLI) : create+start, stdio hérités, code = init.
/// Le bundle doit exister (prepare_bundle). Nettoie l'état runtime après.
pub async fn run_fg(bin: &Path, id: &str, bundle: &Path) -> Result<i32, OciError> {
    let bundle = bundle.to_string_lossy().to_string();
    let status = tokio::process::Command::new(bin)
        .args([
            "--cgroup-manager=cgroupfs",
            "run",
            "--bundle",
            &bundle,
            "--no-pivot",
            id,
        ])
        .status()
        .await
        .map_err(OciError::from)?;
    let code = status.code().unwrap_or(127);
    let _ = delete(bin, id, true).await;
    Ok(code)
}

pub async fn start(bin: &Path, id: &str) -> Result<(), OciError> {
    run_cmd(bin, &["--cgroup-manager=cgroupfs", "start", id]).await?;
    Ok(())
}

/// PID init via `<runtime> state` (JSON {"pid":…,"status":"running"}).
pub async fn state_pid(bin: &Path, id: &str) -> Result<(u32, String), OciError> {
    let out = run_cmd(bin, &["state", id]).await?;
    let v: serde_json::Value =
        serde_json::from_str(&out).map_err(|e| OciError::Runtime(format!("state JSON : {e}")))?;
    let pid = v.get("pid").and_then(|p| p.as_u64()).unwrap_or(0) as u32;
    let status = v
        .get("status")
        .and_then(|s| s.as_str())
        .unwrap_or("unknown")
        .to_string();
    Ok((pid, status))
}

pub async fn kill(bin: &Path, id: &str, sig: &str) -> Result<(), OciError> {
    run_cmd(bin, &["kill", id, sig]).await?;
    Ok(())
}

pub async fn delete(bin: &Path, id: &str, force: bool) -> Result<(), OciError> {
    if force {
        run_cmd(bin, &["delete", "--force", id]).await?;
    } else {
        run_cmd(bin, &["delete", id]).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_opts() -> OciOptions {
        OciOptions {
            hostname: "test".into(),
            args: vec!["/bin/sh".into()],
            env: vec!["PATH=/bin".into()],
            workdir: "/".into(),
            uid: 0,
            gid: 0,
            memory_limit: Some(64 * 1024 * 1024),
            cpu_quota: Some(50000),
            cpu_period: Some(100000),
            pids_limit: Some(128),
            no_new_privs: true,
            ..Default::default()
        }
    }

    #[test]
    fn spec_namespaces_et_resources() {
        let spec = build_config(&sample_opts(), "rudocker/abc", None);
        assert_eq!(spec["ociVersion"], "1.0.2");
        let ns: Vec<String> = spec["linux"]["namespaces"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["type"].as_str().unwrap().to_string())
            .collect();
        for want in ["pid", "mount", "uts", "ipc", "user"] {
            assert!(ns.contains(&want.to_string()), "ns {want} manquant");
        }
        assert!(
            !ns.contains(&"network".to_string()),
            "net doit rester partagé"
        );
        assert_eq!(
            spec["linux"]["resources"]["memory"]["limit"],
            64 * 1024 * 1024
        );
        assert_eq!(spec["linux"]["resources"]["cpu"]["quota"], 50000);
        assert_eq!(spec["linux"]["resources"]["pids"]["limit"], 128);
        assert_eq!(spec["linux"]["cgroupsPath"], "rudocker/abc");
        assert_eq!(spec["process"]["noNewPrivileges"], true);
    }

    #[test]
    fn overlay_mount_ajoute() {
        let ov = OverlaySpec {
            lower: "/l".into(),
            upper: "/u".into(),
            work: "/w".into(),
        };
        let spec = build_config(&sample_opts(), "rudocker/x", Some(&ov));
        let mnt = spec["mounts"].as_array().unwrap();
        let ov_mnt = mnt.iter().find(|m| m["destination"] == "/").unwrap();
        assert_eq!(ov_mnt["type"], "overlay");
    }
}
