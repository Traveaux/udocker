//! Superviseur de services : instances isolées, anti-doublon, autostart.
//!
//! Un *service* = un conteneur rudocker (rootfs propre) + une commande.
//! Chaque instance a son propre conteneur et son propre proot : deux
//! instances d'un même logiciel ne partagent ni rootfs ni état.
//!
//! Anti-doublon : un démarrage vérifie qu'aucun proot ne tourne déjà sur le
//! rootfs du conteneur, et prend un verrou exclusif (flock) par service pour
//! que deux `start` concurrents ne se marchent pas dessus.
//!
//! Autostart : `rudocker service install-boot` installe un script
//! Termux:Boot (`~/.termux/boot/`) ou une unité systemd utilisateur.

use anyhow::{bail, Context, Result};
use rudocker_daemon::models::ExecConfig;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::emit_json;

// ---------------------------------------------------------------------------
// Format de déclaration (YAML)
// ---------------------------------------------------------------------------

/// Liste d'environnement acceptant mapping YAML ou liste `KEY=VAL`.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum EnvList {
    Map(BTreeMap<String, String>),
    List(Vec<String>),
}

impl Default for EnvList {
    fn default() -> Self {
        EnvList::List(Vec::new())
    }
}

impl EnvList {
    fn to_vec(&self) -> Vec<String> {
        match self {
            EnvList::Map(m) => m.iter().map(|(k, v)| format!("{k}={v}")).collect(),
            EnvList::List(l) => l.clone(),
        }
    }
}

/// Déclaration d'un service.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ServiceSpec {
    /// Conteneur cible existant (nom ou id).
    pub container: Option<String>,
    /// Image locale à partir de laquelle créer le conteneur.
    pub image: Option<String>,
    /// Conteneur source à cloner : instance isolée avec son propre rootfs.
    pub clone_from: Option<String>,
    /// Commande (argv) : pas de shell, comme Docker.
    #[serde(default)]
    pub command: Vec<String>,
    /// Variables d'environnement.
    #[serde(default)]
    pub environment: EnvList,
    /// Binds `hote:conteneur`.
    #[serde(default)]
    pub volumes: Vec<String>,
    /// Répertoire de travail dans le conteneur.
    pub workdir: Option<String>,
    /// Utilisateur (`root`, `1000`, `1000:100`).
    pub user: Option<String>,
    /// Fichier de log (défaut : <root>/containers/<id>/container.log).
    pub log: Option<String>,
    /// Démarré automatiquement au boot.
    #[serde(default)]
    pub autostart: bool,
    /// Politique de restart (`no`, `always`, `unless-stopped`, `on-failed`).
    pub restart: Option<String>,
    /// Nombre maximal de descripteurs ouverts tolérés par le service.
    ///
    /// Au-delà, le watchdog considère le service « vivant mais dégradé » et
    /// le redémarre : un client qui fuit ses descripteurs (sockets jamais
    /// fermées) reste en vie mais cesse de faire son travail.
    pub max_fds: Option<u64>,
    /// Durée de vie maximale d'une session avant rafraîchissement (secondes).
    ///
    /// Redémarre le service à l'échéance même s'il paraît sain. Filet de
    /// sécurité pour un client qui perd sa connexion sans fuir de
    /// descripteurs (un client peut ne jamais se reconnecter seul). 0 = jamais.
    pub restart_after: Option<u64>,
    /// Backend (`proot` par défaut).
    pub backend: Option<String>,
}

/// Fichier de déclaration : `services: { nom: spec }`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ServiceFile {
    #[serde(default)]
    pub services: BTreeMap<String, ServiceSpec>,
}

// ---------------------------------------------------------------------------
// Résultats
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "state")]
pub enum ServiceOutcome {
    /// Service démarré.
    Started { pid: u32 },
    /// Service déjà actif (anti-doublon) : pid(s) existant(s).
    AlreadyRunning { pids: Vec<u32> },
    /// Démarrage concurrent déjà en cours (verrou).
    Busy,
    /// Service arrêté.
    Stopped { forced: bool },
    /// Service déjà arrêté.
    NotRunning,
    /// Erreur applicative (le service n'a pas démarré).
    Failed { reason: String },
}

// ---------------------------------------------------------------------------
// Vue interne
// ---------------------------------------------------------------------------

/// Service résolu : déclaration + conteneur + config d'exécution.
struct ServiceView {
    cont: rudocker_state::ContainerRow,
    exec: ExecConfig,
    log: PathBuf,
}

fn service_view(
    root: &Path,
    conn: &rusqlite::Connection,
    svc: &rudocker_state::ServiceRow,
) -> Result<ServiceView> {
    let cont = rudocker_state::resolve_container(conn, &svc.container)?
        .ok_or_else(|| anyhow::anyhow!("conteneur '{}' introuvable", svc.container))?;
    let exec: ExecConfig = serde_json::from_str(&svc.config_json).unwrap_or_default();
    let log = svc
        .log_path
        .clone()
        .map(PathBuf::from)
        .unwrap_or_else(|| rudocker_daemon::lifecycle::log_path_for(root, &cont.id));
    Ok(ServiceView { cont, exec, log })
}

// ---------------------------------------------------------------------------
// apply : déclare les services (idempotent)
// ---------------------------------------------------------------------------

pub(crate) fn cmd_service_apply(root: &Path, file: &Path, as_json: bool) -> Result<()> {
    let raw =
        std::fs::read_to_string(file).with_context(|| format!("lecture {}", file.display()))?;
    let parsed: ServiceFile = serde_yaml::from_str(&raw)
        .with_context(|| format!("YAML invalide : {}", file.display()))?;
    let conn = rudocker_state::open(root)?;
    let mut applied = Vec::new();
    for (name, spec) in &parsed.services {
        let cont = ensure_container(root, &conn, name, spec)?;
        let exec = build_exec(spec);
        let config_json = serde_json::to_string(&exec)?;
        let log = spec
            .log
            .clone()
            .map(|l| expand_home(&l))
            .unwrap_or_else(|| {
                rudocker_daemon::lifecycle::log_path_for(root, &cont.id)
                    .to_string_lossy()
                    .to_string()
            });
        rudocker_state::upsert_service(
            &conn,
            rudocker_state::NewService {
                name,
                container: &cont.id,
                config_json: &config_json,
                log_path: Some(&log),
                autostart: spec.autostart,
                max_fds: spec.max_fds,
                restart_after: spec.restart_after,
            },
        )?;
        applied.push(serde_json::json!({
            "service": name, "container": cont.id,
            "container_name": cont.name, "autostart": spec.autostart,
            "log": log, "max_fds": spec.max_fds,
            "restart_after": spec.restart_after,
        }));
    }
    if as_json {
        emit_json(&serde_json::json!({"applied": applied}));
    } else {
        for a in &applied {
            println!(
                "service {} → conteneur {} (autostart={})",
                a["service"].as_str().unwrap_or("?"),
                a["container_name"]
                    .as_str()
                    .unwrap_or(a["container"].as_str().unwrap_or("?")),
                a["autostart"]
            );
        }
        println!("{} service(s) déclaré(s)", applied.len());
    }
    Ok(())
}

/// Construit l'ExecConfig d'un service (env, binds, workdir, user…).
fn build_exec(spec: &ServiceSpec) -> ExecConfig {
    let mut binds = Vec::new();
    for v in &spec.volumes {
        if let Some((h, c)) = v.split_once(':') {
            binds.push((expand_home(h), c.to_string()));
        }
    }
    ExecConfig {
        env: spec.environment.to_vec(),
        binds,
        user: spec.user.clone().unwrap_or_default(),
        workdir: spec.workdir.clone().unwrap_or_default(),
        cmd: spec.command.clone(),
        entrypoint: Vec::new(),
        restart_policy: spec.restart.clone().unwrap_or_default(),
        ..Default::default()
    }
}

/// Trouve ou crée le conteneur d'un service.
fn ensure_container(
    root: &Path,
    conn: &rusqlite::Connection,
    name: &str,
    spec: &ServiceSpec,
) -> Result<rudocker_state::ContainerRow> {
    // 1. Conteneur explicitement référencé.
    if let Some(c) = &spec.container {
        if let Some(row) = rudocker_state::resolve_container(conn, c)? {
            return Ok(row);
        }
        bail!("conteneur '{c}' introuvable (service '{name}')");
    }
    // 2. Clone d'un conteneur existant : instance isolée (rootfs propre).
    if let Some(src) = &spec.clone_from {
        let source = rudocker_state::resolve_container(conn, src)?
            .ok_or_else(|| anyhow::anyhow!("conteneur source '{src}' introuvable"))?;
        // Un conteneur du même nom existe déjà : on le réutilise.
        if let Some(existing) = rudocker_state::resolve_container(conn, name)? {
            return Ok(existing);
        }
        return clone_container(root, conn, &source, name);
    }
    // 3. Création depuis une image locale.
    if let Some(image) = &spec.image {
        if let Some(existing) = rudocker_state::resolve_container(conn, name)? {
            return Ok(existing);
        }
        let img = rudocker_core::ImageRef::parse(image)
            .with_context(|| format!("référence image invalide '{image}'"))?;
        let store = rudocker_core::store::Store::new(root.to_path_buf());
        let stored = store
            .load_image(&img)?
            .ok_or_else(|| anyhow::anyhow!("image '{image}' absente : `rudocker pull {image}`"))?;
        let src_rootfs = rudocker_core::container::extracted_dir(
            root,
            &img,
            &stored.meta.platform_os,
            &stored.meta.platform_arch,
        );
        let id = rudocker_core::generate_id();
        let backend = spec.backend.clone().unwrap_or_else(|| "auto".to_string());
        let cspec = rudocker_core::container::create_container(
            root,
            &id,
            Some(name),
            &img,
            &src_rootfs,
            &backend,
            Some(rudocker_core::container::ContainerSource {
                kind: "image".to_string(),
                reference: img.to_string(),
            }),
        )?;
        rudocker_state::insert_container(
            conn,
            rudocker_state::NewContainer {
                id: &cspec.id,
                name: cspec.name.as_deref(),
                image_reference: &cspec.image_reference,
                backend: &cspec.backend,
            },
        )?;
        return rudocker_state::resolve_container(conn, &cspec.id)?
            .ok_or_else(|| anyhow::anyhow!("conteneur créé introuvable"));
    }
    bail!("service '{name}' : préciser container, image ou clone_from")
}

/// Duplique un conteneur (rootfs + config) : instance isolée.
pub(crate) fn clone_container(
    root: &Path,
    conn: &rusqlite::Connection,
    src: &rudocker_state::ContainerRow,
    name: &str,
) -> Result<rudocker_state::ContainerRow> {
    if rudocker_state::resolve_container(conn, name)?.is_some() {
        bail!("conteneur '{name}' existe déjà");
    }
    let id = rudocker_core::generate_id();
    let src_rootfs = rudocker_core::container::container_rootfs(root, &src.id);
    let dst_rootfs = rudocker_core::container::container_rootfs(root, &id);
    if !src_rootfs.is_dir() {
        bail!("rootfs absent pour '{}'", src.id);
    }
    let stats = rudocker_core::container::copy_rootfs(&src_rootfs, &dst_rootfs, &[])?;
    if stats.unreadable > 0 || stats.special > 0 {
        eprintln!(
            "avertissement: clone de {} : {} entrée(s) illisible(s), {} spécial(aux)",
            src.id, stats.unreadable, stats.special
        );
    }
    let spec = rudocker_core::container::ContainerSpec {
        id: id.clone(),
        name: Some(name.to_string()),
        image_reference: src.image_reference.clone(),
        backend: src.backend.clone(),
        created_at: now_unix(),
        // Provenance : le rootfs peut être reconstruit depuis le conteneur
        // source (clone) ou depuis l'image.
        source: Some(rudocker_core::container::ContainerSource {
            kind: "clone".to_string(),
            reference: src.id.clone(),
        }),
    };
    let json = serde_json::to_string_pretty(&spec)?;
    std::fs::write(
        rudocker_core::container::container_dir(root, &id).join("container.json"),
        json,
    )?;
    rudocker_state::insert_container(
        conn,
        rudocker_state::NewContainer {
            id: &id,
            name: Some(name),
            image_reference: &spec.image_reference,
            backend: &spec.backend,
        },
    )?;
    // La config d'exécution (env, binds…) est conservée.
    rudocker_state::set_container_config(conn, &id, &src.config_json)?;
    rudocker_state::set_restart_policy(conn, &id, &src.restart_policy)?;
    rudocker_state::resolve_container(conn, &id)?
        .ok_or_else(|| anyhow::anyhow!("conteneur cloné introuvable"))
}

/// Commande `rudocker clone <source> --name <nom>`.
pub(crate) fn cmd_clone(root: &Path, source: &str, name: &str, as_json: bool) -> Result<()> {
    let conn = rudocker_state::open(root)?;
    let src = rudocker_state::resolve_container(&conn, source)?
        .ok_or_else(|| anyhow::anyhow!("conteneur '{source}' introuvable"))?;
    let row = clone_container(root, &conn, &src, name)?;
    if as_json {
        emit_json(&serde_json::json!({
            "id": row.id, "name": row.name, "image": row.image_reference,
            "backend": row.backend,
        }));
    } else {
        println!("instance créée : {} ({})", row.id, name);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// start / stop
// ---------------------------------------------------------------------------

/// Démarre un service (anti-doublon + verrou).
async fn start_one(
    root: &Path,
    conn: &rusqlite::Connection,
    svc: &rudocker_state::ServiceRow,
) -> Result<ServiceOutcome> {
    let view = service_view(root, conn, svc)?;
    let rootfs = rudocker_core::container::container_rootfs(root, &view.cont.id);
    // Anti-doublon : un proot tourne déjà sur ce rootfs ?
    let live = rudocker_runtime::container_pids(&rootfs);
    if !live.is_empty() {
        return Ok(ServiceOutcome::AlreadyRunning { pids: live });
    }
    // Verrou exclusif : évite deux démarrages concurrents.
    let Some(_lock) = lock_service(root, &svc.name)? else {
        return Ok(ServiceOutcome::Busy);
    };
    // Re-vérification sous verrou.
    let live = rudocker_runtime::container_pids(&rootfs);
    if !live.is_empty() {
        return Ok(ServiceOutcome::AlreadyRunning { pids: live });
    }
    // Rootfs purgé (`rudocker prune --containers`) : reconstruction à la
    // demande depuis l'image locale, sans réseau.
    if !rootfs.is_dir() {
        let spec = rudocker_core::container::load_spec(root, &view.cont.id)?;
        rudocker_core::container::restore_container_rootfs(root, &spec)?;
    }
    match spawn_service(root, &view).await {
        Ok((pid, started)) => {
            rudocker_state::set_running(
                conn,
                &view.cont.id,
                pid,
                &started,
                &view.log.to_string_lossy(),
            )?;
            Ok(ServiceOutcome::Started { pid })
        }
        Err(e) => Ok(ServiceOutcome::Failed {
            reason: format!("{e:#}"),
        }),
    }
}

/// Arrête un service : TERM de l'invité, puis TERM/KILL du proot.
async fn stop_one(
    root: &Path,
    conn: &rusqlite::Connection,
    svc: &rudocker_state::ServiceRow,
) -> Result<ServiceOutcome> {
    let view = service_view(root, conn, svc)?;
    let rootfs = rudocker_core::container::container_rootfs(root, &view.cont.id);
    let pids = rudocker_runtime::container_pids(&rootfs);
    if pids.is_empty() {
        rudocker_state::set_exited(conn, &view.cont.id, 0)?;
        return Ok(ServiceOutcome::NotRunning);
    }
    // 1. Graceful : le processus invité d'abord (flush des données).
    for p in &pids {
        for c in rudocker_runtime::proot::child_pids(*p) {
            rudocker_runtime::proot::signal_pid(c, rudocker_runtime::proot::SIGTERM);
        }
    }
    let mut forced = false;
    for _ in 0..20 {
        if rudocker_runtime::container_pids(&rootfs).is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    // 2. Le proot est toujours là : TERM puis KILL.
    let remaining = rudocker_runtime::container_pids(&rootfs);
    if !remaining.is_empty() {
        forced = true;
        for p in &remaining {
            rudocker_runtime::proot::signal_pid(*p, rudocker_runtime::proot::SIGTERM);
        }
        for _ in 0..10 {
            if rudocker_runtime::container_pids(&rootfs).is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        for p in rudocker_runtime::container_pids(&rootfs) {
            rudocker_runtime::proot::signal_pid(p, rudocker_runtime::proot::SIGKILL);
        }
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }
    rudocker_state::set_exited(conn, &view.cont.id, if forced { 137 } else { 143 })?;
    Ok(ServiceOutcome::Stopped { forced })
}

pub(crate) async fn cmd_service_start(root: &Path, names: &[String], as_json: bool) -> Result<()> {
    let conn = rudocker_state::open(root)?;
    let targets = select_services(&conn, names)?;
    let mut out = Vec::new();
    for svc in targets {
        let outcome = start_one(root, &conn, &svc).await?;
        if !as_json {
            println!("{} : {}", svc.name, describe(&outcome));
        }
        out.push(serde_json::json!({"service": svc.name, "result": outcome}));
    }
    if as_json {
        emit_json(&serde_json::json!({"started": out}));
    }
    Ok(())
}

pub(crate) async fn cmd_service_stop(root: &Path, names: &[String], as_json: bool) -> Result<()> {
    let conn = rudocker_state::open(root)?;
    let targets = select_services(&conn, names)?;
    let mut out = Vec::new();
    for svc in targets {
        let outcome = stop_one(root, &conn, &svc).await?;
        if !as_json {
            println!("{} : {}", svc.name, describe(&outcome));
        }
        out.push(serde_json::json!({"service": svc.name, "result": outcome}));
    }
    if as_json {
        emit_json(&serde_json::json!({"stopped": out}));
    }
    Ok(())
}

pub(crate) async fn cmd_service_restart(
    root: &Path,
    names: &[String],
    as_json: bool,
) -> Result<()> {
    let conn = rudocker_state::open(root)?;
    let targets = select_services(&conn, names)?;
    let mut out = Vec::new();
    for svc in targets {
        let _ = stop_one(root, &conn, &svc).await?;
        let outcome = start_one(root, &conn, &svc).await?;
        if !as_json {
            println!("{} : {}", svc.name, describe(&outcome));
        }
        out.push(serde_json::json!({"service": svc.name, "result": outcome}));
    }
    if as_json {
        emit_json(&serde_json::json!({"restarted": out}));
    }
    Ok(())
}

/// Démarre tous les services (autostart uniquement si `only_autostart`).
pub(crate) async fn cmd_service_start_all(
    root: &Path,
    only_autostart: bool,
    as_json: bool,
) -> Result<()> {
    let conn = rudocker_state::open(root)?;
    let all = rudocker_state::list_services(&conn)?;
    let targets: Vec<_> = all
        .into_iter()
        .filter(|s| !only_autostart || s.autostart)
        .collect();
    let mut out = Vec::new();
    for svc in targets {
        let outcome = start_one(root, &conn, &svc).await?;
        if !as_json {
            println!("{} : {}", svc.name, describe(&outcome));
        }
        out.push(serde_json::json!({"service": svc.name, "result": outcome}));
    }
    if as_json {
        emit_json(&serde_json::json!({"started": out}));
    }
    Ok(())
}

pub(crate) async fn cmd_service_stop_all(root: &Path, as_json: bool) -> Result<()> {
    let conn = rudocker_state::open(root)?;
    let targets = rudocker_state::list_services(&conn)?;
    let mut out = Vec::new();
    for svc in targets {
        let outcome = stop_one(root, &conn, &svc).await?;
        if !as_json {
            println!("{} : {}", svc.name, describe(&outcome));
        }
        out.push(serde_json::json!({"service": svc.name, "result": outcome}));
    }
    if as_json {
        emit_json(&serde_json::json!({"stopped": out}));
    }
    Ok(())
}

/// Sélection des services (par nom) ou tous si `names` est vide.
fn select_services(
    conn: &rusqlite::Connection,
    names: &[String],
) -> Result<Vec<rudocker_state::ServiceRow>> {
    let all = rudocker_state::list_services(conn)?;
    if names.is_empty() {
        return Ok(all);
    }
    let mut out = Vec::new();
    for n in names {
        let row = rudocker_state::get_service(conn, n)?
            .ok_or_else(|| anyhow::anyhow!("service '{n}' inconnu"))?;
        out.push(row);
    }
    Ok(out)
}

fn describe(o: &ServiceOutcome) -> String {
    match o {
        ServiceOutcome::Started { pid } => format!("démarré (pid {pid})"),
        ServiceOutcome::AlreadyRunning { pids } => format!(
            "déjà actif (pid {})",
            pids.iter()
                .map(|p| p.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ),
        ServiceOutcome::Busy => "déjà en cours de démarrage (verrou)".to_string(),
        ServiceOutcome::Stopped { forced } => {
            if *forced {
                "arrêté (forcé)".to_string()
            } else {
                "arrêté".to_string()
            }
        }
        ServiceOutcome::NotRunning => "déjà arrêté".to_string(),
        ServiceOutcome::Failed { reason } => format!("échec : {reason}"),
    }
}

// ---------------------------------------------------------------------------
// watchdog : redémarrage automatique sur crash
// ---------------------------------------------------------------------------

/// Backoff de base entre deux tentatives de redémarrage (secondes).
pub(crate) const WD_BASE_BACKOFF: u64 = 60;
/// Backoff maximal entre deux tentatives (secondes).
pub(crate) const WD_MAX_BACKOFF: u64 = 900;
/// Durée de vie minimale d'un service pour être considéré stable (secondes).
const WD_STABLE_AFTER: i64 = 120;
/// Passes consécutives au-dessus de `max_fds` avant de conclure à une fuite.
///
/// Une rafale de trafic ouvre légitimement plusieurs sockets pendant quelques
/// secondes (mesuré : 14 sockets ≈ 41 descripteurs pour un client actif,
/// contre 4 à 7 au repos). Exiger deux passes sépare ce pic transitoire d'une
/// fuite qui,
/// elle, ne redescend jamais.
const WD_DEGRADED_PASSES: u32 = 2;

/// État de santé d'un service observé par le watchdog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServiceHealth {
    /// Vivant et dans des bornes acceptables.
    Healthy,
    /// Le processus a disparu.
    Dead,
    /// Vivant mais pathologique (fuite de descripteurs).
    Degraded,
}

/// Classe l'état de santé d'un service à partir de l'observation terrain.
fn service_health(live: &[u32], fds: u64, max_fds: u64) -> ServiceHealth {
    if live.is_empty() {
        return ServiceHealth::Dead;
    }
    if max_fds > 0 && fds > max_fds {
        return ServiceHealth::Degraded;
    }
    ServiceHealth::Healthy
}

/// Compteur de passes dégradées : renvoie `true` quand la fuite est confirmée.
///
/// Toute observation non dégradée remet le compteur à zéro : un pic isolé de
/// descripteurs (rafale de trafic) ne doit jamais déclencher de redémarrage.
/// Une reprise doit-elle durcir le backoff ?
///
/// Un crash rapide (mort moins de `WD_STABLE_AFTER` après son démarrage) et
/// une fuite de descripteurs comptent comme des échecs ; un rafraîchissement
/// planifié (`restart_after`), non : c'est un comportement attendu.
fn counts_as_failure(health: ServiceHealth, quick: bool) -> bool {
    health == ServiceHealth::Degraded || (quick && health == ServiceHealth::Dead)
}

fn track_degraded(streak: &mut u32, health: ServiceHealth) -> bool {
    if health != ServiceHealth::Degraded {
        *streak = 0;
        return false;
    }
    *streak = streak.saturating_add(1);
    *streak >= WD_DEGRADED_PASSES
}

/// État persistant du watchdog : backoff par service.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct WatchdogState {
    #[serde(default)]
    services: BTreeMap<String, WatchdogEntry>,
}

/// Backoff courant d'un service.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct WatchdogEntry {
    /// Crashs consécutifs.
    failures: u32,
    /// Dernière tentative de redémarrage (unix).
    last_attempt: i64,
    /// Passes consécutives où le service était dégradé (fuite de descripteurs).
    #[serde(default)]
    degraded: u32,
}

fn watchdog_state_path(root: &Path) -> PathBuf {
    root.join("watchdog.json")
}

fn load_watchdog_state(root: &Path) -> WatchdogState {
    std::fs::read_to_string(watchdog_state_path(root))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

fn save_watchdog_state(root: &Path, state: &WatchdogState) -> Result<()> {
    let path = watchdog_state_path(root);
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(state)?)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// Une politique de restart prend-elle en charge un crash ?
fn policy_restarts_crash(policy: &str) -> bool {
    matches!(
        policy,
        "always" | "unless-stopped" | "on-failed" | "on-failure"
    )
}

/// Délai avant la prochaine tentative (backoff exponentiel borné).
fn watchdog_delay(base: u64, max: u64, failures: u32) -> u64 {
    let factor = 1u64 << failures.min(16);
    base.saturating_mul(factor).min(max)
}

/// Décision du watchdog pour un service donné.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WatchdogDecision {
    /// Ne pas toucher au service.
    Skip,
    /// Relancer le service.
    Restart,
}

/// Décide s'il faut relancer un service dont le conteneur est mort.
///
/// Invariant : un arrêt explicite (`rudocker service stop`) marque le
/// conteneur `exited` dans la base ; il n'est **jamais** relancé, quelle que
/// soit la politique. Seul un crash (la base dit encore `running` alors que
/// le proot a disparu) est repris en charge.
fn watchdog_decision(
    policy: &str,
    db_status: &str,
    failures: u32,
    last_attempt: i64,
    now: i64,
    base: u64,
    max: u64,
) -> WatchdogDecision {
    if db_status != "running" {
        return WatchdogDecision::Skip;
    }
    if !policy_restarts_crash(policy) {
        return WatchdogDecision::Skip;
    }
    let delay = watchdog_delay(base, max, failures) as i64;
    if last_attempt != 0 && now - last_attempt < delay {
        return WatchdogDecision::Skip; // Backoff : trop tôt pour retenter.
    }
    WatchdogDecision::Restart
}

/// Timestamp unix du champ `started_at` (RFC3339) d'un conteneur.
fn started_at_unix(raw: &Option<String>) -> Option<i64> {
    let s = raw.as_ref()?;
    let dt = time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).ok()?;
    Some(dt.unix_timestamp())
}

/// Le service a-t-il atteint sa durée de vie maximale (`restart_after`) ?
///
/// `None` ou 0 = jamais. Une date de démarrage absente ou illisible ne
/// déclenche rien : mieux vaut ne pas redémarrer que redémarrer à l'aveugle.
fn restart_due(started_at: &Option<String>, restart_after: Option<u64>, now: i64) -> bool {
    let Some(secs) = restart_after.filter(|s| *s > 0) else {
        return false;
    };
    started_at_unix(started_at).is_some_and(|t| now - t >= secs as i64)
}

/// Une passe de watchdog : relance les services crashés selon leur politique.
async fn watchdog_pass(root: &Path, base: u64, max: u64) -> Result<Vec<serde_json::Value>> {
    let conn = rudocker_state::open(root)?;
    let mut state = load_watchdog_state(root);
    let now = now_unix();
    let mut actions = Vec::new();
    for svc in rudocker_state::list_services(&conn)? {
        let Ok(view) = service_view(root, &conn, &svc) else {
            continue;
        };
        // Rotation des logs : le watchdog passe une fois par minute, c'est
        // le rythme qui borne la taille des logs d'un service bavard sans
        // redémarrer le service (copytruncate : le descripteur O_APPEND du
        // processus reste valide).
        match crate::logrotate::rotate_if_needed(&view.log, crate::logrotate::max_bytes_from_env())
        {
            Ok(Some(size)) => eprintln!(
                "{} : log archivé ({} octets → {})",
                svc.name,
                size,
                view.log.display()
            ),
            Ok(None) => {}
            Err(e) => eprintln!("[warn] rotation du log de {} : {e:#}", svc.name),
        }
        let rootfs = rudocker_core::container::container_rootfs(root, &view.cont.id);
        let live = rudocker_runtime::container_pids(&rootfs);
        // Descripteurs ouverts par le service (processus invité + enfants).
        let fds = if live.is_empty() {
            0
        } else {
            rudocker_runtime::proot::fd_count_tree(live[0])
        };
        let health = service_health(&live, fds, svc.max_fds.unwrap_or(0));
        // Rafraîchissement périodique : même sain, un service peut avoir
        // perdu sa connexion sans fuir de descripteurs (un client peut ne
        // jamais se reconnecter seul). `restart_after` borne la durée de vie
        // d'une session ; c'est le seul filet pour ce cas silencieux.
        let due = restart_due(&view.cont.started_at, svc.restart_after, now);
        if health == ServiceHealth::Healthy {
            // Vivant, sain et dans sa fenêtre : plus de backoff.
            state.services.remove(&svc.name);
            if !due {
                continue;
            }
        } else if health == ServiceHealth::Degraded {
            // Fuite de descripteurs : une seule passe au-dessus du seuil peut
            // être un pic légitime (rafale de trafic). On exige deux passes
            // consécutives — soit ~60 s avec le cron du watchdog — avant de
            // conclure à une fuite, ce qui permet un seuil proche du repos.
            let e = state.services.entry(svc.name.clone()).or_default();
            if !track_degraded(&mut e.degraded, health) {
                continue;
            }
        } else if let Some(e) = state.services.get_mut(&svc.name) {
            track_degraded(&mut e.degraded, health);
        }
        // Le conteneur est mort, ou vivant mais dégradé. Un arrêt explicite
        // (`rudocker service stop`) le marque `exited` : on respecte
        // l'intention de l'utilisateur. Seul un crash (la base dit encore
        // `running`) est repris en charge.
        let entry = state.services.get(&svc.name);
        let failures = entry.map(|e| e.failures).unwrap_or(0);
        let last_attempt = entry.map(|e| e.last_attempt).unwrap_or(0);
        if watchdog_decision(
            &view.exec.restart_policy,
            &view.cont.status,
            failures,
            last_attempt,
            now,
            base,
            max,
        ) != WatchdogDecision::Restart
        {
            continue;
        }
        // Crash rapide (mort moins de WD_STABLE_AFTER après son démarrage) :
        // on durcit le backoff pour ne pas marteler un serveur distant.
        let quick = started_at_unix(&view.cont.started_at)
            .map(|t| now - t < WD_STABLE_AFTER)
            .unwrap_or(false);
        let entry = state.services.entry(svc.name.clone()).or_default();
        if counts_as_failure(health, quick) {
            // Un service dégradé est un échec à part entière : le backoff
            // doit croître, sinon on le redémarre toutes les 60 s.
            entry.failures = entry.failures.saturating_add(1);
        }
        entry.degraded = 0;
        entry.last_attempt = now;
        // Remise en route. Le conteneur est déjà mort : `start_one` suffit
        // (l'anti-doublon vérifie qu'aucun proot ne tourne encore). En cas
        // d'échec, le statut reste `running` : la passe suivante retentera
        // après le backoff.
        let outcome = if health == ServiceHealth::Dead {
            start_one(root, &conn, &svc).await?
        } else {
            // Vivant mais à remplacer (fuite ou échéance) : on repart d'un
            // processus neuf, le client ne se reconnecte jamais seul.
            let _ = stop_one(root, &conn, &svc).await?;
            let started = start_one(root, &conn, &svc).await?;
            if !matches!(started, ServiceOutcome::Started { .. }) {
                // `stop_one` a marqué le conteneur `exited` : on remet
                // l'état `running` pour que la passe suivante retente.
                rudocker_state::mark_expected_running(&conn, &view.cont.id)?;
            }
            started
        };
        let ok = matches!(outcome, ServiceOutcome::Started { .. });
        if !ok {
            entry.failures = entry.failures.saturating_add(1);
        }
        actions.push(serde_json::json!({
            "ts": now_rfc3339(),
            "service": svc.name,
            "action": if ok { "restarted" } else { "failed" },
            "reason": match health {
                ServiceHealth::Dead => "crash",
                ServiceHealth::Degraded => "fd_leak",
                ServiceHealth::Healthy => "uptime",
            },
            "fds": fds,
            "outcome": outcome,
            "failures": entry.failures,
            "next_delay_s": watchdog_delay(base, max, entry.failures),
        }));
    }
    save_watchdog_state(root, &state)?;
    Ok(actions)
}

/// `rudocker service watchdog` : surveille les services et relance les crashés.
///
/// `--once` fait une seule passe (utile depuis cron) ; sans option, la
/// commande boucle avec `--interval`. Le backoff est exponentiel et borné :
/// un service qui crash-loope n'est pas relancé plus souvent qu'un service
/// stable, ce qui évite de marteler un serveur distant.
pub(crate) async fn cmd_service_watchdog(
    root: &Path,
    once: bool,
    interval: u64,
    base_backoff: u64,
    max_backoff: u64,
    as_json: bool,
) -> Result<()> {
    loop {
        let actions = watchdog_pass(root, base_backoff, max_backoff).await?;
        if as_json {
            emit_json(&serde_json::json!({"watchdog": actions}));
        } else {
            for a in &actions {
                let ts = a["ts"].as_str().unwrap_or("?");
                let name = a["service"].as_str().unwrap_or("?");
                let action = a["action"].as_str().unwrap_or("?");
                let failures = a["failures"].as_u64().unwrap_or(0);
                let reason = a["reason"].as_str().unwrap_or("crash");
                let fds = a["fds"].as_u64().unwrap_or(0);
                if reason == "fd_leak" {
                    println!(
                        "{ts} {name} : {action} (dégradé : {fds} descripteurs ouverts, \
                         échecs consécutifs : {failures})"
                    );
                } else if reason == "uptime" {
                    println!(
                        "{ts} {name} : {action} (rafraîchissement : durée de vie maximale \
                         atteinte, échecs consécutifs : {failures})"
                    );
                } else {
                    println!("{ts} {name} : {action} (échecs consécutifs : {failures})");
                }
            }
        }
        if once {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_secs(interval.max(1))).await;
    }
}

// ---------------------------------------------------------------------------
// ls / status / logs
// ---------------------------------------------------------------------------

pub(crate) fn cmd_service_ls(root: &Path, as_json: bool) -> Result<()> {
    let conn = rudocker_state::open(root)?;
    let list = rudocker_state::list_services(&conn)?;
    let mut rows = Vec::new();
    for svc in &list {
        let live = rudocker_runtime::container_pids(&rudocker_core::container::container_rootfs(
            root,
            &svc.container,
        ));
        let cont_name = rudocker_state::resolve_container(&conn, &svc.container)?
            .and_then(|c| c.name)
            .unwrap_or_default();
        rows.push(serde_json::json!({
            "name": svc.name,
            "container": svc.container,
            "container_name": cont_name,
            "running": !live.is_empty(),
            "pids": live,
            "autostart": svc.autostart,
            "log": svc.log_path,
            "max_fds": svc.max_fds,
            "restart_after": svc.restart_after,
            "fds": if live.is_empty() {
                0
            } else {
                rudocker_runtime::proot::fd_count_tree(live[0])
            },
        }));
    }
    if as_json {
        emit_json(&serde_json::json!(rows));
    } else {
        println!(
            "{:<16} {:<16} {:<10} {:<8} AUTOSTART",
            "SERVICE", "CONTENEUR", "ÉTAT", "PID"
        );
        for r in &rows {
            let pids = r["pids"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .map(|v| v.to_string())
                        .collect::<Vec<_>>()
                        .join(",")
                })
                .unwrap_or_default();
            println!(
                "{:<16} {:<16} {:<10} {:<8} {}",
                r["name"].as_str().unwrap_or("?"),
                r["container_name"].as_str().unwrap_or("?"),
                if r["running"].as_bool().unwrap_or(false) {
                    "running"
                } else {
                    "stopped"
                },
                pids,
                r["autostart"]
            );
        }
    }
    Ok(())
}

pub(crate) async fn cmd_service_logs(
    root: &Path,
    name: &str,
    tail: Option<usize>,
    follow: bool,
    as_json: bool,
) -> Result<()> {
    let conn = rudocker_state::open(root)?;
    let svc = rudocker_state::get_service(&conn, name)?
        .ok_or_else(|| anyhow::anyhow!("service '{name}' inconnu"))?;
    let view = service_view(root, &conn, &svc)?;
    if !view.log.exists() {
        bail!("log absent : {}", view.log.display());
    }
    let content = std::fs::read_to_string(&view.log).unwrap_or_default();
    let lines: Vec<&str> = content.lines().collect();
    let start = match tail {
        Some(n) => lines.len().saturating_sub(n),
        None => 0,
    };
    if as_json {
        emit_json(&serde_json::json!({
            "service": name, "log": view.log, "lines": &lines[start..],
        }));
    } else {
        for l in &lines[start..] {
            println!("{l}");
        }
    }
    if follow {
        let mut pos = content.len();
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            let Ok(data) = std::fs::read(&view.log) else {
                continue;
            };
            if data.len() > pos {
                let chunk = String::from_utf8_lossy(&data[pos..]).to_string();
                pos = data.len();
                print!("{chunk}");
                use std::io::Write;
                let _ = std::io::stdout().flush();
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// autostart
// ---------------------------------------------------------------------------

/// Installe l'autostart : script Termux:Boot et/ou unité systemd utilisateur.
pub(crate) fn cmd_service_install_boot(root: &Path, as_json: bool) -> Result<()> {
    let exe = std::env::current_exe()?;
    let mut installed = Vec::new();

    // Termux:Boot (~/.termux/boot/rudocker-services).
    if rudocker_core::net::is_termux() {
        let boot_dir = dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".termux")
            .join("boot");
        std::fs::create_dir_all(&boot_dir)?;
        let script = boot_dir.join("rudocker-services");
        let content = "#!/data/data/com.termux/files/usr/bin/bash\n\
             # Autostart rudocker (Termux:Boot)\n\
             export PATH=\"$PREFIX/bin:$PATH\"\n\
             \"$PREFIX/bin/rudocker\" service start-all --autostart >> \"$HOME/rudocker-boot.log\" 2>&1\n";
        std::fs::write(&script, content)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
        }
        installed.push(serde_json::json!({
            "kind": "termux-boot", "path": script.to_string_lossy(),
            "note": "l'application Termux:Boot doit être installée",
        }));
    }

    // systemd utilisateur.
    if Path::new("/run/systemd/system").is_dir() {
        let unit_dir = dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".config")
            .join("systemd")
            .join("user");
        std::fs::create_dir_all(&unit_dir)?;
        let unit = unit_dir.join("rudocker-services.service");
        let content = format!(
            "[Unit]\nDescription=rudocker services (instances isolées)\n\
             After=network.target\n\n[Service]\nType=oneshot\nRemainAfterExit=yes\n\
             ExecStart={} service start-all\n\n[Install]\nWantedBy=default.target\n",
            exe.to_string_lossy()
        );
        std::fs::write(&unit, content)?;
        installed.push(serde_json::json!({
            "kind": "systemd-user", "path": unit.to_string_lossy(),
            "note": "systemctl --user enable --now rudocker-services",
        }));
    }

    if installed.is_empty() {
        bail!("aucun mécanisme d'autostart détecté (Termux:Boot ou systemd utilisateur)");
    }
    let _ = root;
    if as_json {
        emit_json(&serde_json::json!({"installed": installed}));
    } else {
        for i in &installed {
            println!(
                "{} : {}",
                i["kind"].as_str().unwrap_or("?"),
                i["path"].as_str().unwrap_or("?")
            );
            if let Some(note) = i["note"].as_str() {
                println!("  → {note}");
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// interne
// ---------------------------------------------------------------------------

/// Lance le processus invité en arrière-plan (setsid → survit au CLI).
async fn spawn_service(root: &Path, view: &ServiceView) -> Result<(u32, String)> {
    let rootfs = rudocker_core::container::container_rootfs(root, &view.cont.id);
    let mut argv_cmd = view.exec.entrypoint.clone();
    argv_cmd.extend(view.exec.cmd.clone());
    if argv_cmd.is_empty() {
        argv_cmd.push("/bin/sh".to_string());
    }
    let flag = if view.cont.backend.is_empty() {
        "auto"
    } else {
        view.cont.backend.as_str()
    };
    let backend = crate::effective_backend(root, flag)?;
    let workdir = if view.exec.workdir.is_empty() {
        None
    } else {
        Some(view.exec.workdir.clone())
    };
    let env: Vec<(String, String)> = view
        .exec
        .env
        .iter()
        .filter_map(|e| {
            e.split_once('=')
                .map(|(k, v)| (k.to_string(), v.to_string()))
        })
        .collect();
    let argv = match backend.as_str() {
        "proot" => {
            let bin = rudocker_runtime::proot::find_proot(root)
                .ok_or_else(|| anyhow::anyhow!("proot introuvable (setup --install-proot)"))?;
            let opts = rudocker_runtime::proot::ProotOptions {
                binds: view.exec.binds.clone(),
                workdir,
                emulate_root: view.exec.user == "root" || view.exec.user == "0",
                env: vec![],
            };
            rudocker_runtime::proot::build_argv(&bin, &rootfs, &opts, &argv_cmd)
        }
        "bwrap" => {
            let bin = rudocker_runtime::bwrap::find_bwrap()
                .ok_or_else(|| anyhow::anyhow!("bwrap introuvable"))?;
            let opts = rudocker_runtime::bwrap::BwrapOptions {
                binds: view.exec.binds.clone(),
                workdir,
                env: vec![],
            };
            rudocker_runtime::bwrap::build_argv(&bin, &rootfs, &opts, &argv_cmd)
        }
        "direct" => {
            let exe = std::env::current_exe().context("chemin du binaire rudocker")?;
            let opts = rudocker_runtime::direct::DirectOptions {
                binds: view.exec.binds.clone(),
                workdir,
                env,
                user: view.exec.user.clone(),
                hostname: view.cont.id.clone(),
            };
            rudocker_runtime::direct::helper_argv(&exe, &rootfs, &opts, &argv_cmd)
                .map_err(|e| anyhow::anyhow!("{e}"))?
        }
        "native" => {
            let tier = rudocker_runtime::tier::detect(root).selected;
            if tier < rudocker_runtime::Tier::UserNs {
                bail!("backend native indisponible (palier actuel : {tier})");
            }
            let exe = std::env::current_exe().context("chemin du binaire rudocker")?;
            let opts = rudocker_runtime::native::NativeOptions {
                rootfs,
                cmd: argv_cmd,
                env,
                workdir,
                hostname: view.cont.id.clone(),
                binds: view.exec.binds.clone(),
                user: view.exec.user.clone(),
                tier,
                id: view.cont.id.clone(),
                resources: Default::default(),
                no_new_privs: true,
                readonly_rootfs: false,
            };
            rudocker_runtime::native::helper_argv(&exe, &opts)
                .map_err(|e| anyhow::anyhow!("{e}"))?
        }
        other => bail!(
            "backend '{other}' non supporté par le superviseur (auto|proot|bwrap|direct|native)"
        ),
    };
    // Log : création si absent, append sinon.
    if let Some(parent) = view.log.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Rotation avant ouverture : un log hérité trop volumineux est archivé
    // dans `<log>.1` au lieu de grossir indéfiniment. Une erreur de rotation
    // ne doit pas empêcher le service de démarrer.
    if let Err(e) =
        crate::logrotate::rotate_if_needed(&view.log, crate::logrotate::max_bytes_from_env())
    {
        eprintln!("[warn] rotation du log {} : {e:#}", view.log.display());
    }
    let log_file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&view.log)
        .with_context(|| format!("log {}", view.log.display()))?;
    let stdout = log_file.try_clone()?;
    let stderr = log_file.try_clone()?;
    let mut cmd = tokio::process::Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    cmd.stdin(std::process::Stdio::null());
    cmd.stdout(std::process::Stdio::from(stdout));
    cmd.stderr(std::process::Stdio::from(stderr));
    // Termux injecte LD_PRELOAD=libtermux-exec-ld-preload.so : ce preload
    // réécrit les chemins (`/bin/sh` → `$PREFIX/bin/sh`) et casse les scripts
    // du conteneur (ENOENT sur l'interpréteur). On le retire avant d'appliquer
    // l'environnement du conteneur (qui peut redéfinir LD_LIBRARY_PATH pour
    // l'invité, exactement comme le fait udocker).
    cmd.env_remove("LD_PRELOAD");
    cmd.env_remove("LD_LIBRARY_PATH");
    cmd.env_remove("LD_AUDIT");
    for e in &view.exec.env {
        if let Some((k, v)) = e.split_once('=') {
            cmd.env(k, v);
        }
    }
    cmd.kill_on_drop(false);
    // Détachement : nouvelle session → survit à la fin du CLI.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid() est async-signal-safe, aucun état Rust touché.
        unsafe {
            cmd.as_std_mut().pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    let child = cmd.spawn().with_context(|| format!("spawn {}", argv[0]))?;
    let pid = child
        .id()
        .ok_or_else(|| anyhow::anyhow!("pid inconnu après spawn"))?;
    let started = now_rfc3339();
    Ok((pid, started))
}

/// Verrou exclusif par service (flock) : empêche les démarrages concurrents.
fn lock_service(root: &Path, name: &str) -> Result<Option<std::fs::File>> {
    let dir = root.join("locks");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{}.lock", sanitize(name)));
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("verrou {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        // SAFETY: fd valide, flock n'alloue pas.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            return Ok(None);
        }
    }
    Ok(Some(file))
}

fn sanitize(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn expand_home(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest).to_string_lossy().to_string();
        }
    }
    path.to_string()
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn now_rfc3339() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "0001-01-01T00:00:00Z".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_service_yaml() {
        let yaml = r#"
services:
  worker:
    clone_from: worker
    command: ["./worker", "--accept"]
    environment:
      HOME: /app
      TERM: xterm-256color
    volumes: ["/var/lib/worker:/data"]
    workdir: /app
    autostart: true
    restart: unless-stopped
  agent:
    container: agent
    command: ["/usr/local/bin/agent", "start"]
    environment:
      - HOME=/
    log: ~/agent.log
"#;
        let file: ServiceFile = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(file.services.len(), 2);
        let worker = &file.services["worker"];
        assert_eq!(worker.clone_from.as_deref(), Some("worker"));
        assert_eq!(worker.command.len(), 2);
        assert!(worker.autostart);
        let env = worker.environment.to_vec();
        assert!(env.contains(&"HOME=/app".to_string()));
        assert_eq!(worker.volumes.len(), 1);
        let agent = &file.services["agent"];
        assert_eq!(agent.environment.to_vec(), vec!["HOME=/".to_string()]);
        assert_eq!(agent.log.as_deref(), Some("~/agent.log"));
        assert!(!agent.autostart);
    }

    #[test]
    fn exec_config_construit() {
        let spec = ServiceSpec {
            command: vec!["/bin/echo".into(), "hi".into()],
            environment: EnvList::List(vec!["A=1".into()]),
            volumes: vec!["/host:/cont".into()],
            workdir: Some("/app".into()),
            user: Some("root".into()),
            restart: Some("always".into()),
            ..Default::default()
        };
        let exec = build_exec(&spec);
        assert_eq!(exec.cmd, vec!["/bin/echo", "hi"]);
        assert_eq!(exec.env, vec!["A=1"]);
        assert_eq!(exec.binds, vec![("/host".to_string(), "/cont".to_string())]);
        assert_eq!(exec.workdir, "/app");
        assert_eq!(exec.user, "root");
        assert_eq!(exec.restart_policy, "always");
    }

    #[test]
    fn watchdog_sante_et_fuite() {
        // Pas de processus : mort, quel que soit le seuil.
        assert_eq!(service_health(&[], 0, 64), ServiceHealth::Dead);
        // Seuil absent (0) : jamais dégradé.
        assert_eq!(service_health(&[42], 10_000, 0), ServiceHealth::Healthy);
        // Sous le seuil : sain. Au-dessus : dégradé.
        assert_eq!(service_health(&[42], 35, 64), ServiceHealth::Healthy);
        assert_eq!(service_health(&[42], 65, 64), ServiceHealth::Degraded);
    }

    #[test]
    fn watchdog_fuite_confirmee_sur_deux_passes() {
        let mut streak = 0u32;
        // Un pic isolé de descripteurs ne suffit pas.
        assert!(!track_degraded(&mut streak, ServiceHealth::Degraded));
        assert_eq!(streak, 1);
        // Deuxième passe consécutive : fuite confirmée.
        assert!(track_degraded(&mut streak, ServiceHealth::Degraded));
        // Une passe saine remet le compteur à zéro.
        assert!(!track_degraded(&mut streak, ServiceHealth::Healthy));
        assert_eq!(streak, 0);
        assert!(!track_degraded(&mut streak, ServiceHealth::Degraded));
        // Idem après un arrêt.
        let mut streak = 5u32;
        assert!(!track_degraded(&mut streak, ServiceHealth::Dead));
        assert_eq!(streak, 0);
    }

    #[test]
    fn watchdog_echec_ou_rafraichissement() {
        // Crash rapide : échec (backoff durci).
        assert!(counts_as_failure(ServiceHealth::Dead, true));
        // Crash après une vie stable : pas de durcissement supplémentaire.
        assert!(!counts_as_failure(ServiceHealth::Dead, false));
        // Fuite : échec, même si le processus a vécu longtemps.
        assert!(counts_as_failure(ServiceHealth::Degraded, false));
        assert!(counts_as_failure(ServiceHealth::Degraded, true));
        // Rafraîchissement planifié : jamais un échec.
        assert!(!counts_as_failure(ServiceHealth::Healthy, true));
        assert!(!counts_as_failure(ServiceHealth::Healthy, false));
    }

    #[test]
    fn watchdog_rafraichissement_periodique() {
        let raw = Some("2026-12-13T00:00:00Z".to_string());
        let start = started_at_unix(&raw).expect("timestamp");
        // Pas d'échéance : jamais.
        assert!(!restart_due(&raw, None, start + 100_000));
        assert!(!restart_due(&raw, Some(0), start + 100_000));
        // Sous l'échéance : rien ; à l'échéance : rafraîchir.
        assert!(!restart_due(&raw, Some(7200), start + 7199));
        assert!(restart_due(&raw, Some(7200), start + 7200));
        assert!(restart_due(&raw, Some(7200), start + 9000));
        // Date absente ou illisible : ne rien déclencher.
        assert!(!restart_due(&None, Some(7200), start + 100_000));
        assert!(!restart_due(
            &Some("pas une date".to_string()),
            Some(7200),
            start + 100_000
        ));
    }

    #[test]
    fn watchdog_backoff_croit_et_est_borne() {
        // Premier crash : délai de base. Puis doublement jusqu'au plafond.
        assert_eq!(watchdog_delay(60, 900, 0), 60);
        assert_eq!(watchdog_delay(60, 900, 1), 120);
        assert_eq!(watchdog_delay(60, 900, 2), 240);
        assert_eq!(watchdog_delay(60, 900, 3), 480);
        assert_eq!(watchdog_delay(60, 900, 4), 900);
        // Plafond : pas de débordement même avec beaucoup d'échecs.
        assert_eq!(watchdog_delay(60, 900, 30), 900);
        assert_eq!(watchdog_delay(u64::MAX, u64::MAX, 16), u64::MAX);
    }

    #[test]
    fn watchdog_politiques_de_restart() {
        assert!(policy_restarts_crash("always"));
        assert!(policy_restarts_crash("unless-stopped"));
        assert!(policy_restarts_crash("on-failed"));
        assert!(!policy_restarts_crash("no"));
        assert!(!policy_restarts_crash(""));
        assert!(!policy_restarts_crash("inconnu"));
    }

    #[test]
    fn watchdog_arbitrage() {
        let t = 1_000_000i64;
        // Crash + politique adaptée : relance.
        assert_eq!(
            watchdog_decision("unless-stopped", "running", 0, 0, t, 60, 900),
            WatchdogDecision::Restart
        );
        // Arrêt explicite : jamais de relance, même avec `always`.
        assert_eq!(
            watchdog_decision("unless-stopped", "exited", 0, 0, t, 60, 900),
            WatchdogDecision::Skip
        );
        assert_eq!(
            watchdog_decision("always", "exited", 0, 0, t, 60, 900),
            WatchdogDecision::Skip
        );
        // Jamais démarré : rien à relancer.
        assert_eq!(
            watchdog_decision("always", "created", 0, 0, t, 60, 900),
            WatchdogDecision::Skip
        );
        // Politique sans restart : rien à relancer.
        assert_eq!(
            watchdog_decision("no", "running", 0, 0, t, 60, 900),
            WatchdogDecision::Skip
        );
        // Backoff : une tentative récente est différée.
        assert_eq!(
            watchdog_decision("unless-stopped", "running", 0, t - 10, t, 60, 900),
            WatchdogDecision::Skip
        );
        // Backoff écoulé : nouvelle tentative.
        assert_eq!(
            watchdog_decision("unless-stopped", "running", 0, t - 61, t, 60, 900),
            WatchdogDecision::Restart
        );
        // Backoff plus long après plusieurs échecs.
        assert_eq!(
            watchdog_decision("unless-stopped", "running", 3, t - 300, t, 60, 900),
            WatchdogDecision::Skip
        );
        assert_eq!(
            watchdog_decision("unless-stopped", "running", 3, t - 481, t, 60, 900),
            WatchdogDecision::Restart
        );
    }

    #[test]
    fn watchdog_detecte_service_vivant_mais_degrade() {
        // Vivant, sous le seuil : sain.
        assert_eq!(service_health(&[123], 42, 512), ServiceHealth::Healthy);
        // Aucun processus : mort.
        assert_eq!(service_health(&[], 0, 512), ServiceHealth::Dead);
        // Vivant mais trop de descripteurs : dégradé (fuite).
        assert_eq!(service_health(&[123], 11_208, 512), ServiceHealth::Degraded);
        // Seuil désactivé (0) : jamais de faux positif.
        assert_eq!(service_health(&[123], 11_208, 0), ServiceHealth::Healthy);
        // Exactement au seuil : encore sain.
        assert_eq!(service_health(&[123], 512, 512), ServiceHealth::Healthy);
    }

    #[test]
    fn watchdog_lit_started_at_rfc3339() {
        let raw = Some("2026-12-05T15:00:00Z".to_string());
        let ts = started_at_unix(&raw).expect("timestamp");
        assert_eq!(ts, 1_796_482_800);
        assert!(started_at_unix(&None).is_none());
        assert!(started_at_unix(&Some("pas une date".to_string())).is_none());
    }

    #[test]
    fn watchdog_etat_persistent() {
        let root = std::env::temp_dir().join(format!("rudocker-wd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut state = WatchdogState::default();
        state.services.insert(
            "worker".to_string(),
            WatchdogEntry {
                failures: 3,
                last_attempt: 1_766_937_600,
                degraded: 1,
            },
        );
        save_watchdog_state(&root, &state).unwrap();
        let loaded = load_watchdog_state(&root);
        assert_eq!(loaded.services["worker"].failures, 3);
        assert_eq!(loaded.services["worker"].last_attempt, 1_766_937_600);
        assert_eq!(loaded.services["worker"].degraded, 1);
        // Un état écrit par une version sans `degraded` reste lisible.
        std::fs::write(
            watchdog_state_path(&root),
            br#"{"services":{"worker":{"failures":2,"last_attempt":1}}}"#,
        )
        .unwrap();
        assert_eq!(load_watchdog_state(&root).services["worker"].degraded, 0);
        // Un fichier corrompu ne doit pas empêcher le watchdog de tourner.
        std::fs::write(watchdog_state_path(&root), b"{pas du json").unwrap();
        assert!(load_watchdog_state(&root).services.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn clone_cree_un_conteneur_isole() {
        let root = std::env::temp_dir().join(format!("rudocker-clone-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let conn = rudocker_state::open(&root).unwrap();
        // Rootfs source (hors dépôt) avec un fichier d'état.
        let src_root = root.join("srcroot");
        std::fs::create_dir_all(src_root.join("data")).unwrap();
        std::fs::write(src_root.join("data").join("state"), b"source").unwrap();
        let src_id = "srcid";
        let img = rudocker_core::ImageRef::parse("demo/app:latest").unwrap();
        rudocker_core::container::create_container(
            &root,
            src_id,
            Some("src"),
            &img,
            &src_root,
            "proot",
            None,
        )
        .unwrap();
        rudocker_state::insert_container(
            &conn,
            rudocker_state::NewContainer {
                id: src_id,
                name: Some("src"),
                image_reference: "demo/app:latest",
                backend: "proot",
            },
        )
        .unwrap();
        let src = rudocker_state::resolve_container(&conn, "src")
            .unwrap()
            .unwrap();
        let clone = clone_container(&root, &conn, &src, "dst").unwrap();
        assert_ne!(clone.id, src.id);
        assert_eq!(clone.name.as_deref(), Some("dst"));
        // Rootfs distincts : l'état n'est pas partagé.
        let src_state =
            rudocker_core::container::container_rootfs(&root, src_id).join("data/state");
        let dst_state =
            rudocker_core::container::container_rootfs(&root, &clone.id).join("data/state");
        assert!(src_state.is_file());
        assert!(dst_state.is_file());
        // Écrire dans l'instance ne touche pas la source.
        std::fs::write(&dst_state, b"clone-modifie").unwrap();
        assert_eq!(std::fs::read(&src_state).unwrap(), b"source");
        assert_eq!(std::fs::read(&dst_state).unwrap(), b"clone-modifie");
        let _ = std::fs::remove_dir_all(&root);
    }
}
