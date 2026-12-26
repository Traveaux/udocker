//! rudocker CLI : pull / images / doctor / create / run / ps / rm / rmi / inspect / exec / setup / daemon.
//! Attribution : dérivé d'udocker (indigo-dc, Apache-2.0).

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use rudocker_core::{ImageRef, Platform, ProgressEvent, Store};
use std::path::{Path, PathBuf};

mod build_cmd;
mod compose_cmd;
mod logrotate;
mod migrate_cmd;
mod supervisor;

#[derive(Debug, Parser)]
#[command(
    name = "rudocker",
    version,
    about = "rudocker : conteneurs rootless + démon compatible Wings"
)]
struct Cli {
    /// Racine données (défaut ~/.rudocker, ou $RUDOCKER_DIR).
    #[arg(long, global = true, env = "RUDOCKER_DIR")]
    repo: Option<PathBuf>,
    /// Sortie JSON.
    #[arg(long, global = true)]
    json: bool,
    /// Verbeux (--verbose, --verbose --verbose).
    #[arg(long, action = clap::ArgAction::Count, global = true, verbatim_doc_comment)]
    verbose: u8,
    #[command(subcommand)]
    cmd: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Télécharge une image (registry OCI, multi-arch, vérif sha256).
    Pull {
        /// Ex : busybox, fedora:39, quay.io/org/img:tag
        image: String,
        /// Platform os/arch (défaut linux/amd64).
        #[arg(long, default_value = "linux/amd64")]
        platform: String,
    },
    /// Liste les images locales.
    Images {},
    /// Diagnostique l'hôte et le backend choisi.
    Doctor {},
    /// Crée un conteneur depuis une image déjà pullée.
    Create {
        /// Image (doit être pullée, sinon `pull` d'abord).
        image: String,
        /// Nom optionnel du conteneur.
        #[arg(long)]
        name: Option<String>,
        /// Platform de l'image (défaut linux/amd64).
        #[arg(long, default_value = "linux/amd64")]
        platform: String,
        /// Backend : auto|direct|proot|native|bwrap|crun|runc|youki (défaut auto).
        #[arg(long, default_value = "auto")]
        backend: String,
        /// Mode offline : utilise le seed busybox embarqué, zéro réseau
        /// (réservé aux images busybox).
        #[arg(long)]
        offline: bool,
    },
    /// Exécute une commande dans un conteneur (ou image → création auto).
    Run {
        /// Conteneur (id, préfixe, nom) ou image si --image est passé.
        target: String,
        /// Traiter target comme image (pull si absente, création auto).
        #[arg(long)]
        image: bool,
        /// Commande à exécuter (défaut : /bin/sh).
        #[arg(trailing_var_arg = true)]
        command: Vec<String>,
        /// Bind host:cont (répétable).
        #[arg(short = 'v', long = "volume")]
        volume: Vec<String>,
        /// Env KEY=VAL ou KEY (depuis l'hôte), répétable.
        #[arg(short = 'e', long = "env")]
        env: Vec<String>,
        /// Workdir dans le conteneur.
        #[arg(short = 'w', long = "workdir")]
        workdir: Option<String>,
        /// User : root, 0, 1000 ou 1000:100 (émulation -0 sous proot).
        #[arg(short = 'u', long = "user")]
        user: Option<String>,
        /// Supprime le conteneur après exécution (seulement si création auto).
        #[arg(long)]
        rm: bool,
        /// Backend : auto|direct|proot|native|bwrap|crun|runc|youki (défaut auto).
        #[arg(long, default_value = "auto")]
        backend: String,
        /// Platform si pull auto (défaut linux/amd64).
        #[arg(long, default_value = "linux/amd64")]
        platform: String,
        /// Mode offline : seed busybox embarqué, zéro réseau (image busybox).
        #[arg(long)]
        offline: bool,
    },
    /// Liste les conteneurs.
    Ps {},
    /// Supprime des conteneurs.
    Rm {
        /// Ids, préfixes ou noms.
        containers: Vec<String>,
    },
    /// Supprime des images locales.
    Rmi {
        /// Refs image.
        images: Vec<String>,
        /// Force même si un conteneur référence l'image.
        #[arg(short = 'f', long)]
        force: bool,
    },
    /// Détails bas niveau (conteneur ou image).
    Inspect {
        /// Id/nom de conteneur ou ref image.
        target: String,
    },
    /// Installation et réglages : proot/busybox embarqués, backend par conteneur.
    Setup {
        /// Télécharge et installe proot statique dans <root>/bin/proot.
        #[arg(long)]
        install_proot: bool,
        /// Installe le busybox embarqué (<root>/bin/busybox) + seed rootfs offline.
        #[arg(long)]
        install_busybox: bool,
        /// Backend à assigner (auto|direct|proot|native|bwrap|crun|runc|youki) — exige un conteneur.
        #[arg(long)]
        execmode: Option<String>,
        /// Conteneur cible pour --execmode.
        container: Option<String>,
    },
    /// Lance le démon Docker-compatible sur <root>/docker.sock (avant-plan).
    Daemon {},
    /// Exécute une commande dans un conteneur existant (one-shot, hérite stdio).
    Exec {
        /// Conteneur (id, préfixe, nom).
        container: String,
        /// Commande à exécuter (défaut : /bin/sh).
        #[arg(trailing_var_arg = true)]
        command: Vec<String>,
        /// Env KEY=VAL ou KEY (hôte), répétable.
        #[arg(short = 'e', long = "env")]
        env: Vec<String>,
        /// Workdir dans le conteneur.
        #[arg(short = 'w', long = "workdir")]
        workdir: Option<String>,
        /// User : root (émulation proot -0) ou ignoré sinon.
        #[arg(short = 'u', long = "user")]
        user: Option<String>,
        /// Backend : auto|direct|proot|native|bwrap|crun|runc|youki (défaut : celui du conteneur, sinon auto).
        #[arg(long, default_value = "auto")]
        backend: String,
    },
    /// Stubs Phase 7 (affichent la phase prévue).
    Logs {
        args: Vec<String>,
    },
    Save {
        args: Vec<String>,
    },
    Load {
        args: Vec<String>,
    },
    Import {
        args: Vec<String>,
    },
    Export {
        args: Vec<String>,
    },
    /// Duplique un conteneur (instance isolée avec son propre rootfs).
    Clone {
        /// Conteneur source (nom ou id).
        source: String,
        /// Nom du nouveau conteneur.
        #[arg(long)]
        name: String,
    },
    /// Construit une image depuis un Dockerfile (sous-ensemble sans BuildKit).
    Build {
        /// Tag `repo/image:tag` (défaut : build tag `latest` + contexte).
        #[arg(short = 't', long)]
        tag: Option<String>,
        /// Dockerfile (défaut `<contexte>/Dockerfile`).
        #[arg(short = 'f', long)]
        file: Option<PathBuf>,
        /// Platform (défaut linux/amd64).
        #[arg(long, default_value = "linux/amd64")]
        platform: String,
        /// Contexte (défaut `.`).
        context: Option<PathBuf>,
    },
    /// Orchestre un docker-compose.yml (up/down/ps/logs).
    Compose {
        /// Fichier compose (défaut `./docker-compose.yml` puis `./compose.yml`).
        #[arg(short = 'f', long)]
        file: Option<PathBuf>,
        /// Nom de projet (défaut : dossier parent).
        #[arg(long)]
        project_name: Option<String>,
        #[command(subcommand)]
        action: ComposeAction,
    },
    /// Importe un dépôt udocker 1.3.17 (ex. Termux) sans le modifier.
    Migrate {
        /// Dossier udocker source (défaut `~/.udocker`).
        #[arg(long)]
        udocker_dir: Option<PathBuf>,
        /// Simulation : analyse sans rien écrire.
        #[arg(long)]
        dry_run: bool,
    },
    /// Superviseur de services : instances isolées, anti-doublon, autostart.
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },
    /// Purge les données reconstructibles (rootfs extraits des images).
    Prune {
        /// Purge aussi les journaux de services (hors logs en cours).
        #[arg(long)]
        logs: bool,
        /// Purge le rootfs des conteneurs arrêtés (reconstruit par
        /// `rudocker restore`).
        #[arg(long)]
        containers: bool,
    },
    /// Reconstruit le rootfs d'un conteneur (après `prune --containers`).
    Restore {
        /// Conteneurs à reconstruire.
        #[arg(value_name = "CONTENEUR")]
        targets: Vec<String>,
    },
}

#[derive(Debug, Subcommand)]
enum ServiceAction {
    /// Déclare/actualise les services depuis un fichier YAML.
    Apply {
        /// Fichier de déclaration (YAML).
        #[arg(short, long)]
        file: PathBuf,
    },
    /// Liste les services et leur état réel.
    Ls {},
    /// Démarre un ou plusieurs services (anti-doublon).
    Start {
        /// Noms de services (vide = tous).
        #[arg(value_name = "NOM")]
        names: Vec<String>,
    },
    /// Arrête un ou plusieurs services.
    Stop {
        /// Noms de services (vide = tous).
        #[arg(value_name = "NOM")]
        names: Vec<String>,
    },
    /// Redémarre un ou plusieurs services.
    Restart {
        /// Noms de services (vide = tous).
        #[arg(value_name = "NOM")]
        names: Vec<String>,
    },
    /// Démarre tous les services (--autostart : uniquement ceux marked autostart).
    StartAll {
        /// Ne démarrer que les services marqués autostart.
        #[arg(long)]
        autostart: bool,
    },
    /// Arrête tous les services.
    StopAll {},
    /// Installe l'autostart (Termux:Boot / systemd utilisateur).
    InstallBoot {},
    /// Surveille les services et relance ceux qui ont crashé.
    Watchdog {
        /// Une seule passe (utile depuis cron).
        #[arg(long)]
        once: bool,
        /// Intervalle entre deux passes en mode boucle (secondes).
        #[arg(long, default_value_t = 60)]
        interval: u64,
        /// Backoff initial entre deux tentatives (secondes).
        #[arg(long, default_value_t = supervisor::WD_BASE_BACKOFF)]
        backoff: u64,
        /// Backoff maximal entre deux tentatives (secondes).
        #[arg(long, default_value_t = supervisor::WD_MAX_BACKOFF)]
        max_backoff: u64,
    },
    /// Affiche les logs d'un service.
    Logs {
        /// Nom du service.
        name: String,
        /// Nombre de lignes finales.
        #[arg(short = 'n', long)]
        tail: Option<usize>,
        /// Suit le fichier en continu.
        #[arg(short, long)]
        follow: bool,
    },
}

#[derive(Debug, Subcommand)]
enum ComposeAction {
    /// Crée et démarre (détaché) dans l'ordre depends_on.
    Up {
        /// Construit les images `build:` avant de démarrer.
        #[arg(long)]
        build: bool,
    },
    /// Arrête et supprime (ordre inverse).
    Down {
        /// Supprime aussi les volumes nommés du projet.
        #[arg(short = 'v', long)]
        volumes: bool,
    },
    /// Liste les conteneurs du projet.
    Ps {},
    /// Logs agrégés (` Rudocker compose logs [service]`, tail 100).
    Logs {
        /// Service (défaut : tous).
        service: Option<String>,
    },
}

pub(crate) fn root_dir(repo: &Option<PathBuf>) -> PathBuf {
    if let Some(r) = repo {
        return r.clone();
    }
    rudocker_core::default_root()
}

/// Version courte d'un runtime OCI (`crun --version` première ligne).
fn oci_version(bin: &Path) -> String {
    std::process::Command::new(bin)
        .arg("--version")
        .output()
        .ok()
        .and_then(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .next()
                .map(str::to_string)
        })
        .unwrap_or_else(|| "(version illisible)".to_string())
}

/// Teste la délégation cgroup : crée+supprime un sous-groupe dans notre scope.
/// Retourne le chemin du scope si délégué.
fn cgroup_delegation_probe() -> Option<String> {
    let scope = std::fs::read_to_string("/proc/self/cgroup")
        .ok()?
        .lines()
        .next()?
        .rsplit_once(':')
        .map(|(_, p)| p.to_string())?;
    let dir = std::path::Path::new("/sys/fs/cgroup").join(scope.trim_start_matches('/'));
    let probe = dir.join("rudocker-probe");
    std::fs::create_dir_all(&probe).ok()?;
    let ok = std::fs::remove_dir(&probe).is_ok();
    ok.then(|| dir.to_string_lossy().to_string())
}

pub(crate) fn emit_json(value: &serde_json::Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(value).unwrap_or_default()
    );
}

// ---------------------------------------------------------------- pull/images/doctor (Phase 1, inchangés)
// ----------------------------------------------------------------

async fn cmd_pull(image: &str, platform: &str, root: &Path, as_json: bool) -> Result<()> {
    let img = ImageRef::parse(image).context("référence image invalide")?;
    let plat: Platform = platform.parse().context("platform invalide (os/arch)")?;
    pull_image(&img, &plat, root, as_json).await?;
    Ok(())
}

/// Corps de pull réutilisé par `run --image` (auto-pull). Fine couche CLI sur core::pull.
pub(crate) async fn pull_image(
    img: &ImageRef,
    plat: &Platform,
    root: &Path,
    as_json: bool,
) -> Result<()> {
    if !as_json {
        eprintln!(
            "pull {} [{}] plateforme {}/{}",
            img,
            root.display(),
            plat.os,
            plat.architecture
        );
    }
    let pulled = rudocker_core::pull::pull(img, plat, root, |ev| match ev {
        ProgressEvent::BlobStart { digest, size } => {
            if as_json {
                emit_json(&serde_json::json!({"status":"Pulling","digest":digest,"size":size}));
            } else {
                eprintln!("↓ {digest} ({} octets annoncés)", size.unwrap_or(0));
            }
        }
        ProgressEvent::BlobChunk {
            downloaded, total, ..
        } => {
            if !as_json {
                if let Some(t) = total {
                    if t > 0 {
                        eprint!("\r  {downloaded}/{t} octets");
                    }
                }
            }
        }
        ProgressEvent::BlobDone { digest, .. } => {
            if as_json {
                emit_json(&serde_json::json!({"status":"Downloaded","digest":digest}));
            } else {
                eprintln!("\r✓ {digest}");
            }
        }
        ProgressEvent::Status(s) => eprintln!("{s}"),
    })
    .await?;
    let meta = pulled.meta;
    match rudocker_state::open(root) {
        Ok(conn) => {
            let layers_json = serde_json::to_string(&meta.layers).unwrap_or_default();
            if let Err(e) = rudocker_state::upsert_image(
                &conn,
                rudocker_state::ImageRecord {
                    reference: &meta.reference,
                    registry: &meta.registry,
                    repository: &meta.repository,
                    tag: &meta.tag,
                    manifest_digest: meta.manifest_digest.as_deref(),
                    config_digest: &meta.config_digest,
                    layers_json: &layers_json,
                    os: &meta.platform_os,
                    arch: &meta.platform_arch,
                },
            ) {
                eprintln!("avertissement: index sqlite non écrit ({e})");
            }
        }
        Err(e) => eprintln!("avertissement: sqlite indisponible ({e})"),
    }
    if as_json {
        emit_json(&serde_json::json!({
            "reference": meta.reference,
            "manifest": meta.manifest_digest,
            "config": meta.config_digest,
            "layers": meta.layers,
            "meta_path": pulled.meta_path,
            "rootfs": pulled.rootfs,
        }));
    } else {
        println!("image {} prête", img);
        println!("  meta   : {}", pulled.meta_path.display());
        println!("  rootfs : {}", pulled.rootfs.display());
    }
    Ok(())
}

fn cmd_images(root: &Path, as_json: bool) -> Result<()> {
    let store = Store::new(root.to_path_buf());
    let list = store.list_images()?;
    if as_json {
        emit_json(&serde_json::json!(list
            .iter()
            .map(|s| &s.meta)
            .collect::<Vec<_>>()));
    } else {
        println!("{:<45} {:<12} CONFIG", "IMAGE", "PLATFORM");
        for s in &list {
            println!(
                "{:<45} {:<12} {}",
                s.meta.reference,
                format!("{}/{}", s.meta.platform_os, s.meta.platform_arch),
                s.meta.config_digest
            );
        }
        if list.is_empty() {
            println!("(aucune image — rudocker pull <image>)");
        }
    }
    Ok(())
}

fn cmd_doctor(root: &Path, as_json: bool) -> Result<()> {
    let report = rudocker_runtime::detect_environment(root);
    let tier = rudocker_runtime::tier::detect(root);
    let sock = rudocker_daemon::socket_path(root);
    let bb = rudocker_core::busybox::status(root);
    if as_json {
        emit_json(&serde_json::json!({
            "root": root,
            "socket": sock,
            "api_version": rudocker_daemon::API_VERSION,
            "report": report,
            "tier": tier,
            "busybox": {
                "remote_version": bb.remote_version,
                "installed": bb.installed,
                "installed_path": bb.installed_path,
                "seed_ready": bb.seed_ready,
            },
        }));
    } else {
        println!("rudocker doctor — {}", env!("CARGO_PKG_VERSION"));
        println!("root        : {}", root.display());
        println!("socket      : {} (Phase 3)", sock.display());
        println!(
            "api visée   : {} (Wings latest négociée)",
            rudocker_daemon::API_VERSION
        );
        println!("kernel      : {}", report.kernel);
        println!("distro      : {}", report.distro);
        println!("arch        : {}", report.arch);
        println!(
            "userns      : {} ({})",
            if report.userns_enabled {
                "actifs"
            } else {
                "INACTIFS"
            },
            report
                .userns_max
                .map(|v| v.to_string())
                .unwrap_or_else(|| "?".into())
        );
        println!(
            "cgroup v2   : {}",
            if report.cgroup_v2 {
                "oui"
            } else {
                "non (limites soft seulement)"
            }
        );
        println!(
            "overlayfs   : {}",
            if report.overlayfs { "oui" } else { "non" }
        );
        println!("binaires :");
        for (name, st) in &report.binaries {
            println!(
                "  {:<12} {}",
                name,
                st.path.clone().unwrap_or_else(|| "(absent)".to_string())
            );
        }
        println!(
            "proot embarqué : {}",
            report
                .proot_embedded_path
                .clone()
                .unwrap_or_else(|| "(absent — rudocker setup --install-proot)".to_string())
        );
        println!("runtimes OCI :");
        for name in ["crun", "youki", "runc"] {
            match rudocker_runtime::oci::find_named(name) {
                Some(p) => println!("  {:<12} {} ({})", name, p.display(), oci_version(&p)),
                None => println!("  {name:<12} (absent)"),
            }
        }
        println!(
            "subuid/subgid  : {} / {}",
            rudocker_runtime::oci::subuid_range()
                .map(|(s, c)| format!("{s}:{c}"))
                .unwrap_or_else(|| "(non délégués)".to_string()),
            rudocker_runtime::oci::subgid_range()
                .map(|(s, c)| format!("{s}:{c}"))
                .unwrap_or_else(|| "(non délégués)".to_string()),
        );
        println!(
            "cgroups        : {}",
            cgroup_delegation_probe()
                .unwrap_or_else(|| "(non délégués : limites soft)".to_string())
        );
        println!(
            "busybox distant  : {} — installé : {} — seed offline : {}",
            bb.remote_version
                .clone()
                .unwrap_or_else(|| "(arch non couverte)".to_string()),
            bb.installed_path
                .clone()
                .unwrap_or_else(|| "(absent — rudocker setup --install-busybox)".to_string()),
            if bb.seed_ready {
                "prêt (create/run --offline)"
            } else {
                "non"
            }
        );
        println!("paliers de privilèges :");
        println!(
            "  actif   : {} (backend {})",
            tier.selected.label(),
            tier.active_backend
        );
        println!("  raison  : {}", tier.reason);
        let f = &tier.features;
        println!(
            "  isolat. fs : {:?} | binds : {:?} | pidns : {:?} | uts/ipc : {:?}",
            f.filesystem_isolation, f.binds, f.pid_namespace, f.uts_ipc
        );
        println!(
            "  userns : {:?} | limites dures : {:?} | overlay CoW : {:?} | ports <1024 : {:?} | API Docker : {:?}",
            f.user_namespace, f.hard_limits, f.overlay_cow, f.low_ports, f.docker_api
        );
        for info in &tier.tiers {
            let mark = if info.active {
                "→"
            } else if info.available {
                "✓"
            } else {
                "·"
            };
            println!(
                "  {mark} palier {} {:<14} backend {:<6} {}",
                info.number,
                info.id,
                info.backend,
                if info.available {
                    "disponible"
                } else {
                    "indisponible"
                }
            );
        }
        for w in &tier.warnings {
            println!("  ! {w}");
        }
        if !report.warnings.is_empty() {
            println!("avertissements :");
            for w in &report.warnings {
                println!("  ! {w}");
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- commandes
// ----------------------------------------------------------------

/// Le mode --offline est réservé à busybox (seul rootfs embarqué).
fn require_busybox_offline(img: &ImageRef) -> Result<()> {
    let is_hub = img.registry == rudocker_core::reference::docker_hub_registry();
    let is_busybox = img.repository == "library/busybox" || img.repository == "busybox";
    if is_hub && is_busybox {
        return Ok(());
    }
    bail!("--offline réservé aux images busybox (demandé : {img})");
}

pub(crate) fn parse_volume(s: &str) -> Result<(String, String)> {
    let (h, c) = s
        .split_once(':')
        .ok_or_else(|| anyhow::anyhow!("volume '{s}' : format host:conteneur requis"))?;
    if h.is_empty() || c.is_empty() {
        bail!("volume '{s}' : host et conteneur non vides requis");
    }
    if !c.starts_with('/') {
        bail!("volume '{s}' : le chemin conteneur doit être absolu");
    }
    if !Path::new(h).exists() {
        bail!("volume '{s}' : le chemin hôte n'existe pas");
    }
    Ok((h.to_string(), c.to_string()))
}

pub(crate) fn parse_env_entry(s: &str) -> Result<(String, String)> {
    match s.split_once('=') {
        Some((k, v)) => {
            if k.is_empty() {
                bail!("env '{s}' : nom vide");
            }
            Ok((k.to_string(), v.to_string()))
        }
        None => std::env::var(s)
            .map(|v| (s.to_string(), v))
            .map_err(|_| anyhow::anyhow!("env '{s}' : ni VAL ni variable hôte")),
    }
}

pub(crate) fn normalize_backend_flag(s: &str) -> Result<String> {
    match s.to_lowercase().as_str() {
        "auto" => Ok("auto".to_string()),
        "direct" | "tier0" => Ok("direct".to_string()),
        "proot" | "p1" | "p2" => Ok("proot".to_string()),
        "native" | "rnative" => Ok("native".to_string()),
        "bwrap" | "bubblewrap" => Ok("bwrap".to_string()),
        "crun" | "r1" | "r2" | "r3" => Ok("crun".to_string()),
        "runc" => Ok("runc".to_string()),
        "youki" => Ok("youki".to_string()),
        "fakechroot" | "singularity" => {
            bail!("backend '{s}' : non implémenté (auto|direct|proot|native|bwrap|crun|runc|youki)")
        }
        other => {
            bail!("backend inconnu '{other}' (auto|direct|proot|native|bwrap|crun|runc|youki)")
        }
    }
}

/// Famille OCI (namespaces + cgroups) ?
pub(crate) fn is_oci_backend(backend: &str) -> bool {
    matches!(backend, "crun" | "runc" | "youki")
}

/// Résout le backend effectif selon les paliers de privilèges.
///
/// `auto` choisit le palier le plus haut réellement disponible (root >
/// userns+cgroups > userns > proot > direct). Un backend explicite n'est
/// accepté que s'il est réellement disponible (aucun repli silencieux).
pub(crate) fn effective_backend(root: &Path, flag: &str) -> Result<String> {
    let norm = normalize_backend_flag(flag)?;
    let (_, kind) =
        rudocker_runtime::tier::resolve(root, &norm).map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(kind.to_string())
}

async fn cmd_create(
    image: &str,
    name: Option<&str>,
    platform: &str,
    backend_flag: &str,
    offline: bool,
    root: &Path,
    as_json: bool,
) -> Result<()> {
    let img = ImageRef::parse(image).context("référence image invalide")?;
    let plat: Platform = platform.parse().context("platform invalide (os/arch)")?;
    if let Some(n) = name {
        if n.is_empty() || n.contains('/') || n.contains(' ') {
            bail!("nom de conteneur invalide '{n}'");
        }
    }
    let backend = effective_backend(root, backend_flag)?;
    // Source du rootfs : seed busybox embarqué (offline) ou image pullée.
    let src: PathBuf;
    if offline {
        require_busybox_offline(&img)?;
        if !as_json {
            eprintln!("offline : seed busybox embarqué (zéro réseau)");
        }
        src = rudocker_core::busybox::materialize_seed(root)?;
        let _ = plat;
    } else {
        let store = Store::new(root.to_path_buf());
        let stored = store.load_image(&img)?.ok_or_else(|| {
            anyhow::anyhow!(
                "image {} absente : `rudocker pull {}` d'abord (ou --offline pour busybox)",
                img,
                img.short()
            )
        })?;
        // Le rootfs extrait doit exister : s'il a été purgé, il est
        // reconstruit depuis les blobs locaux (<root>/layers/), sans réseau.
        src = store.ensure_extracted(&stored.meta)?;
        let _ = plat; // platform fixée par l'image pullée (rappelée dans meta).
    }
    let id = rudocker_core::generate_id();
    let spec = rudocker_core::container::create_container(
        root,
        &id,
        name,
        &img,
        &src,
        &backend,
        Some(rudocker_core::container::ContainerSource {
            kind: "image".to_string(),
            reference: img.to_string(),
        }),
    )?;
    let conn = rudocker_state::open(root)?;
    rudocker_state::insert_container(
        &conn,
        rudocker_state::NewContainer {
            id: &spec.id,
            name: spec.name.as_deref(),
            image_reference: &spec.image_reference,
            backend: &spec.backend,
        },
    )
    .context("index sqlite")?;
    if as_json {
        emit_json(&serde_json::json!({
            "id": spec.id, "name": spec.name,
            "image": spec.image_reference, "backend": spec.backend,
            "rootfs": rudocker_core::container::container_rootfs(root, &spec.id),
        }));
    } else {
        println!("conteneur créé : {}", spec.id);
        if let Some(n) = &spec.name {
            println!("  nom     : {n}");
        }
        println!("  image   : {}", spec.image_reference);
        println!("  backend : {}", spec.backend);
    }
    Ok(())
}

/// Purge les données reconstructibles : rootfs extraits des images (reconstruits
/// à la demande depuis `<root>/layers/`), rootfs des conteneurs arrêtés
/// (reconstruits par `rudocker restore`) et, en option, journaux de services.
fn cmd_prune(root: &Path, logs: bool, containers: bool, as_json: bool) -> Result<()> {
    let extracted = root.join("extracted");
    let freed = dir_size(&extracted);
    if extracted.exists() {
        std::fs::remove_dir_all(&extracted)
            .with_context(|| format!("suppression {}", extracted.display()))?;
    }
    let mut logs_freed = 0u64;
    if logs {
        let conn = rudocker_state::open(root)?;
        for svc in rudocker_state::list_services(&conn)? {
            let Some(path) = svc.log_path.clone() else {
                continue;
            };
            let p = PathBuf::from(path);
            if !p.is_file() {
                continue;
            }
            logs_freed += p.metadata().map(|m| m.len()).unwrap_or(0);
            if let Ok(f) = std::fs::OpenOptions::new().write(true).open(&p) {
                let _ = f.set_len(0);
            }
        }
    }
    // Rootfs des conteneurs arrêtés : supprimés, mais le conteneur reste
    // déclaré (reconstructible via `rudocker restore`).
    let mut pruned: Vec<String> = Vec::new();
    let mut containers_freed = 0u64;
    if containers {
        let conn = rudocker_state::open(root)?;
        for row in rudocker_state::list_containers(&conn)? {
            let rootfs = rudocker_core::container::container_rootfs(root, &row.id);
            if !rootfs.is_dir() {
                continue;
            }
            // Un conteneur en cours d'exécution garde son rootfs.
            if !rudocker_runtime::container_pids(&rootfs).is_empty() {
                continue;
            }
            containers_freed += dir_size(&rootfs);
            std::fs::remove_dir_all(&rootfs)
                .with_context(|| format!("suppression {}", rootfs.display()))?;
            pruned.push(row.id.clone());
        }
    }
    if as_json {
        emit_json(&serde_json::json!({
            "extracted_freed_bytes": freed,
            "logs_truncated_bytes": logs_freed,
            "containers_pruned": pruned,
            "containers_freed_bytes": containers_freed,
        }));
    } else {
        println!(
            "purge : {} Mo de rootfs extraits (reconstruits à la demande)",
            freed / (1024 * 1024)
        );
        if containers {
            println!(
                "purge : {} Mo de rootfs de conteneurs arrêtés ({} conteneur(s) — `rudocker restore`)",
                containers_freed / (1024 * 1024),
                pruned.len()
            );
            for id in &pruned {
                println!("  purgé : {id}");
            }
        }
        if logs {
            println!(
                "purge : {} Mo de journaux tronqués",
                logs_freed / (1024 * 1024)
            );
        }
    }
    Ok(())
}

/// Reconstruit le rootfs d'un conteneur depuis sa provenance (image locale ou
/// conteneur source). Aucune écriture réseau : les couches sont locales.
fn cmd_restore(root: &Path, targets: &[String], as_json: bool) -> Result<()> {
    let conn = rudocker_state::open(root)?;
    let rows = rudocker_state::list_containers(&conn)?;
    let mut restored = Vec::new();
    for target in targets {
        let row = rows
            .iter()
            .find(|r| r.id == *target || r.name.as_deref() == Some(target.as_str()))
            .ok_or_else(|| anyhow::anyhow!("conteneur '{target}' introuvable"))?;
        let spec = rudocker_core::container::load_spec(root, &row.id)
            .with_context(|| format!("spec de '{}'", row.id))?;
        let rootfs = rudocker_core::container::container_rootfs(root, &row.id);
        let label = row.name.clone().unwrap_or_else(|| row.id.clone());
        if rootfs.is_dir() {
            if !as_json {
                println!("{label} : rootfs déjà présent");
            }
            continue;
        }
        rudocker_core::container::restore_container_rootfs(root, &spec)
            .with_context(|| format!("restauration de '{target}'"))?;
        restored.push(row.id.clone());
        if !as_json {
            println!("{label} : rootfs reconstruit");
        }
    }
    if as_json {
        emit_json(&serde_json::json!({"restored": restored}));
    }
    Ok(())
}

/// Taille cumulée d'un répertoire (octets).
fn dir_size(path: &Path) -> u64 {
    let mut total = 0u64;
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_dir() {
            total += dir_size(&entry.path());
        } else {
            total += meta.len();
        }
    }
    total
}

/// Complète le statut SQLite par l'état réel du système : un proot vivant
/// pointant sur le rootfs du conteneur signifie « running ».
fn refresh_runtime_status(
    root: &Path,
    mut row: rudocker_state::ContainerRow,
) -> rudocker_state::ContainerRow {
    if row.backend == "proot" {
        let rootfs = rudocker_core::container::container_rootfs(root, &row.id);
        if let Some(pid) = rudocker_runtime::container_pid(&rootfs) {
            row.status = "running".to_string();
            row.pid = Some(pid);
        } else if !rootfs.is_dir() {
            // Rootfs purgé : reconstructible via `rudocker restore`.
            row.status = "absent".to_string();
            row.pid = None;
        }
    }
    row
}

fn cmd_ps(root: &Path, as_json: bool) -> Result<()> {
    let conn = rudocker_state::open(root)?;
    let list: Vec<_> = rudocker_state::list_containers(&conn)?
        .into_iter()
        .map(|c| refresh_runtime_status(root, c))
        .collect();
    if as_json {
        emit_json(&serde_json::json!(list));
    } else {
        println!(
            "{:<16} {:<14} {:<45} {:<8} STATUT",
            "ID", "NOM", "IMAGE", "BACKEND"
        );
        for c in &list {
            let status = match c.pid {
                Some(pid) if c.status == "running" => format!("running ({pid})"),
                _ => c.status.clone(),
            };
            println!(
                "{:<16} {:<14} {:<45} {:<8} {}",
                c.id,
                c.name.clone().unwrap_or_default(),
                c.image_reference,
                c.backend,
                status
            );
        }
        if list.is_empty() {
            println!("(aucun conteneur — rudocker create <image>)");
        }
    }
    Ok(())
}

fn cmd_rm(targets: &[String], root: &Path, as_json: bool) -> Result<()> {
    let conn = rudocker_state::open(root)?;
    let mut removed = Vec::new();
    for t in targets {
        let row = rudocker_state::resolve_container(&conn, t)?
            .ok_or_else(|| anyhow::anyhow!("conteneur '{t}' introuvable"))?;
        rudocker_core::container::remove_container_tree(root, &row.id)?;
        rudocker_state::remove_container(&conn, &row.id)?;
        removed.push(row.id.clone());
        if !as_json {
            println!("supprimé : {}", row.id);
        }
    }
    if as_json {
        emit_json(&serde_json::json!({"removed": removed}));
    }
    Ok(())
}

fn cmd_rmi(images: &[String], force: bool, root: &Path, as_json: bool) -> Result<()> {
    let store = Store::new(root.to_path_buf());
    let conn = rudocker_state::open(root)?;
    let containers = rudocker_state::list_containers(&conn).unwrap_or_default();
    let mut removed = Vec::new();
    for image in images {
        let img = ImageRef::parse(image).context("référence image invalide")?;
        let stored = store
            .load_image(&img)?
            .ok_or_else(|| anyhow::anyhow!("image {} absente localement", img))?;
        let used_by: Vec<String> = containers
            .iter()
            .filter(|c| c.image_reference == stored.meta.reference)
            .map(|c| c.id.clone())
            .collect();
        if !used_by.is_empty() && !force {
            bail!(
                "image {} utilisée par {} : --force pour forcer",
                stored.meta.reference,
                used_by.join(",")
            );
        }
        // Blobs non référencés par d'autres images → suppression.
        let others = store.list_images()?;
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
                let p = store.blob_path(d);
                let _ = std::fs::remove_file(&p);
            }
        }
        // Meta + rootfs extrait + index.
        let _ = std::fs::remove_file(&stored.meta_path);
        let rootfs = rudocker_core::container::extracted_dir(
            root,
            &img,
            &stored.meta.platform_os,
            &stored.meta.platform_arch,
        );
        if rootfs.exists() {
            std::fs::remove_dir_all(&rootfs)?;
        }
        rudocker_state::delete_image(&conn, &stored.meta.reference)?;
        removed.push(stored.meta.reference.clone());
        if !as_json {
            println!("image supprimée : {}", stored.meta.reference);
        }
    }
    if as_json {
        emit_json(&serde_json::json!({"removed": removed}));
    }
    Ok(())
}

fn cmd_inspect(target: &str, root: &Path, as_json: bool) -> Result<()> {
    let conn = rudocker_state::open(root)?;
    // Conteneur d'abord (id/préfixe/nom), sinon image.
    if let Some(row) = rudocker_state::resolve_container(&conn, target)? {
        let row = refresh_runtime_status(root, row);
        let spec = rudocker_core::container::load_spec(root, &row.id)?;
        let rootfs = rudocker_core::container::container_rootfs(root, &row.id);
        if as_json || true {
            // inspect toujours JSON (comme docker/udocker).
            emit_json(&serde_json::json!({
                "type": "container",
                "id": row.id, "name": row.name,
                "image": row.image_reference, "backend": row.backend,
                "status": row.status, "pid": row.pid, "created_at": row.created_at,
                "rootfs": rootfs, "spec": spec,
            }));
        }
        return Ok(());
    }
    let img = ImageRef::parse(target).context("ni conteneur ni image valide")?;
    let store = Store::new(root.to_path_buf());
    let stored = store
        .load_image(&img)?
        .ok_or_else(|| anyhow::anyhow!("'{target}' : ni conteneur ni image locale"))?;
    emit_json(&serde_json::json!({
        "type": "image", "meta": stored.meta, "meta_path": stored.meta_path,
    }));
    let _ = as_json;
    Ok(())
}

async fn cmd_setup(
    install_proot: bool,
    install_busybox: bool,
    execmode: Option<&str>,
    container: Option<&str>,
    root: &Path,
    as_json: bool,
) -> Result<()> {
    if install_proot {
        let dest =
            rudocker_runtime::proot::install_embedded(root, |msg| eprintln!("{msg}")).await?;
        if as_json {
            emit_json(&serde_json::json!({"proot": dest}));
        } else {
            println!("proot embarqué : {}", dest.display());
        }
        return Ok(());
    }
    if install_busybox {
        // Téléchargement distant selon l'arch, puis seed 100% local.
        let dest = rudocker_core::busybox::install_bin(root).await?;
        let seed = rudocker_core::busybox::materialize_seed(root)?;
        if as_json {
            emit_json(&serde_json::json!({
                "busybox": dest, "seed": seed,
            }));
        } else {
            println!("busybox installé : {}", dest.display());
            println!("seed offline    : {}", seed.display());
        }
        return Ok(());
    }
    if let Some(mode) = execmode {
        let backend = effective_backend(root, mode)?;
        if backend == "auto" {
            bail!("--execmode attend direct|proot|native|bwrap|crun|runc|youki (pas auto)");
        }
        let ident = container.ok_or_else(|| {
            anyhow::anyhow!("--execmode exige un conteneur : setup --execmode=proot <conteneur>")
        })?;
        let conn = rudocker_state::open(root)?;
        let row = rudocker_state::resolve_container(&conn, ident)?
            .ok_or_else(|| anyhow::anyhow!("conteneur '{ident}' introuvable"))?;
        rudocker_state::set_container_backend(&conn, &row.id, &backend)?;
        // Met à jour aussi container.json.
        let mut spec = rudocker_core::container::load_spec(root, &row.id)?;
        spec.backend = backend.clone();
        std::fs::write(
            rudocker_core::container::container_dir(root, &row.id).join("container.json"),
            serde_json::to_string_pretty(&spec)?,
        )?;
        if as_json {
            emit_json(&serde_json::json!({"id": row.id, "backend": backend}));
        } else {
            println!("{} : backend → {backend}", row.id);
        }
        return Ok(());
    }
    // Sans args : affiche les réglages courants.
    cmd_doctor(root, as_json)
}

/// Parse `--user` CLI ("", "root", "0", "1000", "1000:100") → (uid, gid).
pub(crate) fn parse_user_flag(user: Option<&str>) -> (u32, u32) {
    match user {
        None => (0, 0),
        Some(u) => {
            let (uid, gid) = match u.split_once(':') {
                Some((a, b)) => (a, b),
                None => (u, u),
            };
            let num = |s: &str, fb: u32| {
                if s == "root" || s.is_empty() {
                    0
                } else {
                    s.parse().unwrap_or(fb)
                }
            };
            let uid = num(uid, 0);
            (uid, num(gid, uid))
        }
    }
}

/// Run OCI avant-plan (CLI) : bundle + `run` (stdio hérités, code = init).
#[allow(clippy::too_many_arguments)]
async fn run_oci_foreground(
    root: &Path,
    id: &str,
    backend: &str,
    binds: &[(String, String)],
    env_list: &[(String, String)],
    workdir: Option<&str>,
    user: Option<&str>,
    cmd: &[String],
) -> Result<i32> {
    use rudocker_runtime::oci;
    let bin = oci::find_named(backend).ok_or_else(|| anyhow::anyhow!("{backend} introuvable"))?;
    let container_dir = rudocker_core::container::container_dir(root, id);
    let rootfs = rudocker_core::container::container_rootfs(root, id);
    let (uid, gid) = parse_user_flag(user);
    let env: Vec<String> = env_list.iter().map(|(k, v)| format!("{k}={v}")).collect();
    let opts = oci::OciOptions {
        hostname: id.to_string(),
        args: cmd.to_vec(),
        env,
        workdir: workdir.unwrap_or("/").to_string(),
        uid,
        gid,
        binds: binds.to_vec(),
        tmpfs: vec![],
        readonly_rootfs: false,
        no_new_privs: true,
        ..Default::default()
    };
    let (bundle, tried_overlay) = oci::prepare_bundle(
        &container_dir,
        &rootfs,
        &rudocker_runtime::oci::default_cgroup_path(id),
        &opts,
        id,
    )?;
    // CLI avant-plan : active pids par défaut (best-effort).
    let _ = oci::ensure_controllers(&["pids"]);
    match oci::run_fg(&bin, id, &bundle).await {
        Ok(code) => Ok(code),
        Err(e) if tried_overlay => {
            eprintln!("avertissement: overlay refusé ({e}), repli symlink");
            oci::fallback_plain(
                &container_dir,
                &rootfs,
                &rudocker_runtime::oci::default_cgroup_path(id),
                &opts,
                id,
            )?;
            let bundle = oci::bundle_dir(&container_dir);
            Ok(oci::run_fg(&bin, id, &bundle).await?)
        }
        Err(e) => Err(anyhow::anyhow!("{e}")),
    }
}

/// Commande par défaut d'un conteneur : Entrypoint+Cmd de son image, sinon /bin/sh.
fn default_cmd_for_container(root: &Path, conn: &rusqlite::Connection, id: &str) -> Vec<String> {
    let image_ref = rudocker_state::resolve_container(conn, id)
        .ok()
        .flatten()
        .map(|r| r.image_reference);
    if let Some(ref_str) = image_ref {
        if let Ok(img) = ImageRef::parse(&ref_str) {
            let store = Store::new(root.to_path_buf());
            if let Some(cfg) = store.load_config(&img) {
                let mut argv = cfg.Entrypoint.clone();
                argv.extend(cfg.Cmd.clone());
                if !argv.is_empty() {
                    return argv;
                }
            }
        }
    }
    vec!["/bin/sh".to_string()]
}

#[allow(clippy::too_many_arguments)]
async fn cmd_run(
    target: &str,
    as_image: bool,
    command: &[String],
    volumes: &[String],
    envs: &[String],
    workdir: Option<&str>,
    user: Option<&str>,
    rm_after: bool,
    backend_flag: &str,
    platform: &str,
    offline: bool,
    root: &Path,
    as_json: bool,
) -> Result<()> {
    // Résout cible → (id conteneur, rootfs, backend).
    let conn = rudocker_state::open(root)?;
    let (id, backend_stored, auto_created) = if !as_image {
        if let Some(row) = rudocker_state::resolve_container(&conn, target)? {
            if offline {
                eprintln!("offline ignoré : conteneur existant utilisé tel quel");
            }
            (row.id.clone(), row.backend.clone(), false)
        } else {
            // Repli pratique : si ce n'est pas un conteneur, essaie comme image.
            eprintln!("'{target}' n'est pas un conteneur, essai comme image…");
            (
                resolve_or_pull_image_as_container(
                    target,
                    platform,
                    root,
                    backend_flag,
                    offline,
                    &conn,
                    as_json,
                )
                .await?,
                String::new(),
                true,
            )
        }
    } else {
        (
            resolve_or_pull_image_as_container(
                target,
                platform,
                root,
                backend_flag,
                offline,
                &conn,
                as_json,
            )
            .await?,
            String::new(),
            true,
        )
    };
    // Backend effectif : flag explicite > backend stocké > auto.
    let flag_or_stored = if backend_flag != "auto" {
        backend_flag.to_string()
    } else if !backend_stored.is_empty() {
        backend_stored.clone()
    } else {
        "auto".to_string()
    };
    // L'id est toujours renseigné par les branches ci-dessus.
    if id.is_empty() {
        bail!("interne: id conteneur manquant");
    }
    let spec = rudocker_core::container::load_spec(root, &id)?;
    // Rootfs purgé (`rudocker prune --containers`) : on le reconstruit à la
    // demande plutôt que d'échouer.
    if !rudocker_core::container::container_rootfs(root, &id).is_dir() {
        rudocker_core::container::restore_container_rootfs(root, &spec)
            .with_context(|| format!("rootfs absent de '{target}'"))?;
    }
    let backend = if flag_or_stored == "auto" {
        if spec.backend == "auto" {
            effective_backend(root, "auto")?
        } else {
            spec.backend.clone()
        }
    } else {
        effective_backend(root, &flag_or_stored)?
    };
    let rootfs = rudocker_core::container::container_rootfs(root, &id);
    let mut binds = Vec::new();
    for v in volumes {
        binds.push(parse_volume(v)?);
    }
    let mut env_list = Vec::new();
    for e in envs {
        env_list.push(parse_env_entry(e)?);
    }
    let emulate_root = user == Some("root") || user == Some("0");
    if let Some(u) = user {
        if !emulate_root && matches!(backend.as_str(), "proot" | "bwrap" | "direct") {
            eprintln!(
                "avertissement: --user {u} ignoré sous {backend} (seul 'root' est émulé sous proot ; palier natif requis pour uid non-root)"
            );
        }
    }
    let cmd = if command.is_empty() {
        // Défaut = Entrypoint+Cmd de l'image (sinon /bin/sh).
        default_cmd_for_container(root, &conn, &id)
    } else {
        command.to_vec()
    };
    if !as_json {
        eprintln!("run {id} [{backend}] : {}", cmd.join(" "));
    }
    let code = if backend == "proot" {
        let opts = rudocker_runtime::proot::ProotOptions {
            binds,
            workdir: workdir.map(str::to_string),
            emulate_root,
            env: env_list,
        };
        rudocker_runtime::proot::run(root, &rootfs, &opts, &cmd)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?
    } else if backend == "direct" {
        let opts = rudocker_runtime::direct::DirectOptions {
            binds,
            workdir: workdir.map(str::to_string),
            env: env_list,
            user: user.unwrap_or("").to_string(),
            hostname: id.clone(),
        };
        rudocker_runtime::direct::run(&rootfs, &opts, &cmd)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?
    } else if backend == "native" {
        let tier = rudocker_runtime::tier::detect(root).selected;
        if tier < rudocker_runtime::Tier::UserNs {
            bail!(
                "backend native indisponible (palier actuel : {tier}) : activez les user namespaces ou installez proot"
            );
        }
        let opts = rudocker_runtime::native::NativeOptions {
            rootfs: rootfs.clone(),
            cmd: cmd.clone(),
            env: env_list,
            workdir: workdir.map(str::to_string),
            hostname: id.clone(),
            binds,
            user: user.unwrap_or("").to_string(),
            tier,
            id: id.clone(),
            resources: Default::default(),
            no_new_privs: true,
            readonly_rootfs: false,
        };
        let exe = std::env::current_exe().context("chemin du binaire rudocker")?;
        rudocker_runtime::native::run_foreground(&exe, &opts)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?
    } else if backend == "bwrap" {
        let opts = rudocker_runtime::bwrap::BwrapOptions {
            binds,
            workdir: workdir.map(str::to_string),
            env: env_list,
        };
        rudocker_runtime::bwrap::run(&rootfs, &opts, &cmd)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?
    } else if is_oci_backend(&backend) {
        run_oci_foreground(root, &id, &backend, &binds, &env_list, workdir, user, &cmd).await?
    } else {
        bail!("backend '{backend}' non exécutable");
    };
    if rm_after && auto_created {
        let _ = rudocker_core::container::remove_container_tree(root, &id);
        let _ = rudocker_state::remove_container(&conn, &id);
        if !as_json {
            eprintln!("conteneur éphémère {id} supprimé (--rm)");
        }
    }
    if as_json {
        emit_json(&serde_json::json!({"id": id, "exit_code": code}));
    }
    std::process::exit(code);
}

/// Crée un conteneur depuis une image (pull si absente, seed embarqué si --offline).
async fn resolve_or_pull_image_as_container(
    image: &str,
    platform: &str,
    root: &Path,
    backend_flag: &str,
    offline: bool,
    conn: &rusqlite::Connection,
    as_json: bool,
) -> Result<String> {
    let img = ImageRef::parse(image).context("référence image invalide")?;
    let backend = effective_backend(root, backend_flag)?;
    if offline {
        require_busybox_offline(&img)?;
        if !as_json {
            eprintln!("offline : seed busybox embarqué (zéro réseau)");
        }
        let src = rudocker_core::busybox::materialize_seed(root)?;
        let id = rudocker_core::generate_id();
        let spec = rudocker_core::container::create_container(
            root,
            &id,
            None,
            &img,
            &src,
            &backend,
            Some(rudocker_core::container::ContainerSource {
                kind: "image".to_string(),
                reference: img.to_string(),
            }),
        )?;
        rudocker_state::insert_container(
            conn,
            rudocker_state::NewContainer {
                id: &spec.id,
                name: None,
                image_reference: &spec.image_reference,
                backend: &spec.backend,
            },
        )?;
        if !as_json {
            eprintln!("conteneur auto-créé (offline) : {}", spec.id);
        }
        return Ok(spec.id);
    }
    let plat: Platform = platform.parse().context("platform invalide (os/arch)")?;
    let store = Store::new(root.to_path_buf());
    if store.load_image(&img)?.is_none() {
        pull_image(&img, &plat, root, as_json).await?;
    }
    let stored = store.load_image(&img)?.expect("image pullée à l'instant");
    let src = rudocker_core::container::extracted_dir(
        root,
        &img,
        &stored.meta.platform_os,
        &stored.meta.platform_arch,
    );
    let id = rudocker_core::generate_id();
    let spec = rudocker_core::container::create_container(
        root,
        &id,
        None,
        &img,
        &src,
        &backend,
        Some(rudocker_core::container::ContainerSource {
            kind: "image".to_string(),
            reference: img.to_string(),
        }),
    )?;
    rudocker_state::insert_container(
        conn,
        rudocker_state::NewContainer {
            id: &spec.id,
            name: None,
            image_reference: &spec.image_reference,
            backend: &spec.backend,
        },
    )?;
    if !as_json {
        eprintln!("conteneur auto-créé : {}", spec.id);
    }
    Ok(spec.id)
}

/// Exécute une commande dans un conteneur existant (one-shot, stdio hérités).
#[allow(clippy::too_many_arguments)]
async fn cmd_exec(
    container: &str,
    command: &[String],
    envs: &[String],
    workdir: Option<&str>,
    user: Option<&str>,
    backend_flag: &str,
    root: &Path,
    as_json: bool,
) -> Result<()> {
    let conn = rudocker_state::open(root)?;
    let row = rudocker_state::resolve_container(&conn, container)?
        .ok_or_else(|| anyhow::anyhow!("conteneur '{container}' introuvable"))?;
    // Backend : flag explicite > stocké > auto.
    let backend = if backend_flag != "auto" {
        effective_backend(root, backend_flag)?
    } else if matches!(
        row.backend.as_str(),
        "proot" | "bwrap" | "direct" | "native"
    ) {
        effective_backend(root, &row.backend)?
    } else {
        effective_backend(root, "auto")?
    };
    let rootfs = rudocker_core::container::container_rootfs(root, &row.id);
    // Binds persistés du conteneur (création démon : config_json {binds:[[h,c],…]}).
    let mut binds: Vec<(String, String)> = Vec::new();
    if let Ok(cfg) = serde_json::from_str::<serde_json::Value>(&row.config_json) {
        if let Some(arr) = cfg.get("binds").and_then(|b| b.as_array()) {
            for pair in arr {
                if let (Some(h), Some(c)) = (
                    pair.get(0).and_then(|x| x.as_str()),
                    pair.get(1).and_then(|x| x.as_str()),
                ) {
                    binds.push((h.to_string(), c.to_string()));
                }
            }
        }
    }
    let mut env_list = Vec::new();
    for e in envs {
        env_list.push(parse_env_entry(e)?);
    }
    let emulate_root = user == Some("root") || user == Some("0");
    let cmd = if command.is_empty() {
        vec!["/bin/sh".to_string()]
    } else {
        command.to_vec()
    };
    if !as_json {
        eprintln!("exec {} [{backend}] : {}", row.id, cmd.join(" "));
    }
    let code = if backend == "proot" {
        let opts = rudocker_runtime::proot::ProotOptions {
            binds,
            workdir: workdir.map(str::to_string),
            emulate_root,
            env: env_list,
        };
        // stdio hérités : interactif comme `run`, mais sans création.
        let bin = rudocker_runtime::proot::find_proot(root).ok_or_else(|| {
            anyhow::anyhow!("proot introuvable : `rudocker setup --install-proot`")
        })?;
        let argv = rudocker_runtime::proot::build_argv(&bin, &rootfs, &opts, &cmd);
        let mut c = tokio::process::Command::new(&argv[0]);
        c.args(&argv[1..]);
        for (k, v) in &opts.env {
            c.env(k, v);
        }
        c.status()
            .await
            .map_err(|e| anyhow::anyhow!("exec : {e}"))?
            .code()
            .unwrap_or(127)
    } else if backend == "direct" {
        let opts = rudocker_runtime::direct::DirectOptions {
            binds,
            workdir: workdir.map(str::to_string),
            env: env_list,
            user: user.unwrap_or("").to_string(),
            hostname: row.id.clone(),
        };
        rudocker_runtime::direct::run(&rootfs, &opts, &cmd)
            .await
            .map_err(|e| anyhow::anyhow!("exec : {e}"))?
    } else if backend == "native" {
        let tier = rudocker_runtime::tier::detect(root).selected;
        if tier < rudocker_runtime::Tier::UserNs {
            bail!("backend native indisponible (palier actuel : {tier})");
        }
        let opts = rudocker_runtime::native::NativeOptions {
            rootfs: rootfs.clone(),
            cmd: cmd.clone(),
            env: env_list,
            workdir: workdir.map(str::to_string),
            hostname: row.id.clone(),
            binds,
            user: user.unwrap_or("").to_string(),
            tier,
            id: row.id.clone(),
            resources: Default::default(),
            no_new_privs: true,
            readonly_rootfs: false,
        };
        let exe = std::env::current_exe().context("chemin du binaire rudocker")?;
        rudocker_runtime::native::run_foreground(&exe, &opts)
            .await
            .map_err(|e| anyhow::anyhow!("exec : {e}"))?
    } else if backend == "bwrap" {
        let opts = rudocker_runtime::bwrap::BwrapOptions {
            binds,
            workdir: workdir.map(str::to_string),
            env: env_list,
        };
        let bin = rudocker_runtime::bwrap::find_bwrap()
            .ok_or_else(|| anyhow::anyhow!("bwrap indisponible"))?;
        let argv = rudocker_runtime::bwrap::build_argv(&bin, &rootfs, &opts, &cmd);
        let mut c = tokio::process::Command::new(&argv[0]);
        c.args(&argv[1..]);
        for (k, v) in &opts.env {
            c.env(k, v);
        }
        c.status()
            .await
            .map_err(|e| anyhow::anyhow!("exec : {e}"))?
            .code()
            .unwrap_or(127)
    } else if is_oci_backend(&backend) {
        // `crun exec` dans le conteneur tournant (namespaces hérités).
        let bin = rudocker_runtime::oci::find_named(&backend)
            .ok_or_else(|| anyhow::anyhow!("{backend} introuvable"))?;
        let mut argv = vec![bin.to_string_lossy().to_string(), "exec".to_string()];
        if let Some(u) = user {
            let (uid, gid) = parse_user_flag(Some(u));
            argv.push("--user".to_string());
            argv.push(format!("{uid}:{gid}"));
        }
        for (k, v) in &env_list {
            argv.push("--env".to_string());
            argv.push(format!("{k}={v}"));
        }
        if let Some(w) = workdir {
            argv.push("--cwd".to_string());
            argv.push(w.to_string());
        }
        argv.push(row.id.clone());
        argv.extend(cmd.clone());
        let mut c = tokio::process::Command::new(&argv[0]);
        c.args(&argv[1..]);
        c.status()
            .await
            .map_err(|e| anyhow::anyhow!("exec : {e}"))?
            .code()
            .unwrap_or(127)
    } else {
        anyhow::bail!("backend '{backend}' non exécutable");
    };
    if as_json {
        emit_json(&serde_json::json!({"id": row.id, "exit_code": code}));
    }
    std::process::exit(code);
}

fn main() -> Result<()> {
    // Helpers internes (`__internal-init`, `__direct-exec`) : interceptés avant
    // Clap et avant la création du runtime tokio. Le runtime natif fait `fork`
    // dans un processus mono-thread (sinon interblocage possible).
    let raw_args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if raw_args.len() >= 3 {
        match raw_args[1].to_str() {
            Some("__internal-init") => {
                #[cfg(unix)]
                unsafe {
                    libc::signal(libc::SIGPIPE, libc::SIG_DFL);
                }
                rudocker_runtime::native::init_helper(Path::new(&raw_args[2]));
            }
            Some("__direct-exec") => {
                #[cfg(unix)]
                unsafe {
                    libc::signal(libc::SIGPIPE, libc::SIG_DFL);
                }
                rudocker_runtime::direct::init_helper(Path::new(&raw_args[2]));
            }
            // Proxy de port publié autonome : `__net-proxy <pid> <proto> <host> <conteneur>`.
            Some("__net-proxy") if raw_args.len() >= 6 => {
                let parse = || -> Result<(u32, u16, u16)> {
                    let pid: u32 = raw_args[2]
                        .to_str()
                        .unwrap_or("")
                        .parse()
                        .map_err(|_| anyhow::anyhow!("pid proxy invalide"))?;
                    let host: u16 = raw_args[4]
                        .to_str()
                        .unwrap_or("")
                        .parse()
                        .map_err(|_| anyhow::anyhow!("port hôte proxy invalide"))?;
                    let cont: u16 = raw_args[5]
                        .to_str()
                        .unwrap_or("")
                        .parse()
                        .map_err(|_| anyhow::anyhow!("port conteneur proxy invalide"))?;
                    Ok((pid, host, cont))
                };
                let (pid, host, cont) = parse()?;
                let proto = raw_args[3].to_str().unwrap_or("tcp").to_string();
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .context("runtime tokio proxy")?;
                rt.block_on(rudocker_network::run_proxy_process(host, cont, &proto, pid))
                    .map_err(|e| anyhow::anyhow!("proxy réseau : {e}"))?;
                std::process::exit(0);
            }
            _ => {}
        }
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("runtime tokio")?
        .block_on(run_cli())
}

async fn run_cli() -> Result<()> {
    // Rust ignore SIGPIPE : `println!` paniquerait sur `rudocker images | head`.
    // Comportement CLI standard = terminaison par SIGPIPE ; le démon, lui,
    // doit conserver SIG_IGN pour traiter EPIPE sans mourir.
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    let cli = Cli::parse();
    if matches!(cli.cmd, Command::Daemon {}) {
        #[cfg(unix)]
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        }
    }
    let level = match cli.verbose {
        0 => "warn",
        1 => "info",
        _ => "debug",
    };
    tracing_subscriber::fmt()
        .with_env_filter(format!("rudocker={level}"))
        .with_writer(std::io::stderr)
        .init();
    let root = root_dir(&cli.repo);
    match cli.cmd {
        Command::Pull { image, platform } => cmd_pull(&image, &platform, &root, cli.json).await,
        Command::Images {} => cmd_images(&root, cli.json),
        Command::Doctor {} => cmd_doctor(&root, cli.json),
        Command::Create {
            image,
            name,
            platform,
            backend,
            offline,
        } => {
            cmd_create(
                &image,
                name.as_deref(),
                &platform,
                &backend,
                offline,
                &root,
                cli.json,
            )
            .await
        }
        Command::Run {
            target,
            image,
            command,
            volume,
            env,
            workdir,
            user,
            rm,
            backend,
            platform,
            offline,
        } => {
            cmd_run(
                &target,
                image,
                &command,
                &volume,
                &env,
                workdir.as_deref(),
                user.as_deref(),
                rm,
                &backend,
                &platform,
                offline,
                &root,
                cli.json,
            )
            .await
        }
        Command::Ps {} => cmd_ps(&root, cli.json),
        Command::Rm { containers } => cmd_rm(&containers, &root, cli.json),
        Command::Rmi { images, force } => cmd_rmi(&images, force, &root, cli.json),
        Command::Inspect { target } => cmd_inspect(&target, &root, cli.json),
        Command::Exec {
            container,
            command,
            env,
            workdir,
            user,
            backend,
        } => {
            cmd_exec(
                &container,
                &command,
                &env,
                workdir.as_deref(),
                user.as_deref(),
                &backend,
                &root,
                cli.json,
            )
            .await
        }
        Command::Daemon {} => {
            eprintln!(
                "démon sur {} (Ctrl-C pour arrêter)",
                rudocker_daemon::socket_path(&root).display()
            );
            rudocker_daemon::serve(root)
                .await
                .map_err(|e| anyhow::anyhow!("démon: {e}"))?;
            Ok(())
        }
        Command::Setup {
            install_proot,
            install_busybox,
            execmode,
            container,
        } => {
            cmd_setup(
                install_proot,
                install_busybox,
                execmode.as_deref(),
                container.as_deref(),
                &root,
                cli.json,
            )
            .await
        }
        Command::Migrate {
            udocker_dir,
            dry_run,
        } => migrate_cmd::cmd_migrate(udocker_dir.as_deref(), &root, dry_run, cli.json).await,
        Command::Build {
            tag,
            file,
            platform,
            context,
        } => {
            build_cmd::cmd_build(
                tag.as_deref(),
                file.as_deref(),
                &platform,
                context.as_deref(),
                &root,
                cli.json,
            )
            .await
        }
        Command::Compose {
            file,
            project_name,
            action,
        } => {
            let loaded = compose_cmd::load_compose(file.as_deref(), project_name.as_deref())?;
            match action {
                ComposeAction::Up { build } => {
                    compose_cmd::cmd_compose_up(&root, &loaded, build, cli.json).await
                }
                ComposeAction::Down { volumes } => {
                    compose_cmd::cmd_compose_down(&root, &loaded, volumes, cli.json).await
                }
                ComposeAction::Ps {} => compose_cmd::cmd_compose_ps(&root, &loaded, cli.json),
                ComposeAction::Logs { service } => {
                    compose_cmd::cmd_compose_logs(&root, &loaded, service.as_deref(), cli.json)
                }
            }
        }
        Command::Service { action } => match action {
            ServiceAction::Apply { file } => supervisor::cmd_service_apply(&root, &file, cli.json),
            ServiceAction::Ls {} => supervisor::cmd_service_ls(&root, cli.json),
            ServiceAction::Start { names } => {
                supervisor::cmd_service_start(&root, &names, cli.json).await
            }
            ServiceAction::Stop { names } => {
                supervisor::cmd_service_stop(&root, &names, cli.json).await
            }
            ServiceAction::Restart { names } => {
                supervisor::cmd_service_restart(&root, &names, cli.json).await
            }
            ServiceAction::StartAll { autostart } => {
                supervisor::cmd_service_start_all(&root, autostart, cli.json).await
            }
            ServiceAction::StopAll {} => supervisor::cmd_service_stop_all(&root, cli.json).await,
            ServiceAction::InstallBoot {} => supervisor::cmd_service_install_boot(&root, cli.json),
            ServiceAction::Watchdog {
                once,
                interval,
                backoff,
                max_backoff,
            } => {
                supervisor::cmd_service_watchdog(
                    &root,
                    once,
                    interval,
                    backoff,
                    max_backoff,
                    cli.json,
                )
                .await
            }
            ServiceAction::Logs { name, tail, follow } => {
                supervisor::cmd_service_logs(&root, &name, tail, follow, cli.json).await
            }
        },
        Command::Clone { source, name } => supervisor::cmd_clone(&root, &source, &name, cli.json),
        Command::Prune { logs, containers } => cmd_prune(&root, logs, containers, cli.json),
        Command::Restore { targets } => cmd_restore(&root, &targets, cli.json),
        other => {
            let (name, phase) = match other {
                Command::Logs { .. } => ("logs", "Phase 3"),
                Command::Save { .. } => ("save", "Phase 7"),
                Command::Load { .. } => ("load", "Phase 7"),
                Command::Import { .. } => ("import", "Phase 7"),
                Command::Export { .. } => ("export", "Phase 7"),
                _ => ("?", "?"),
            };
            if cli.json {
                emit_json(
                    &serde_json::json!({"error": format!("commande {name} non implémentée ({phase})")}),
                );
            } else {
                eprintln!("rudocker {name} : non implémenté — prévu {phase}.");
            }
            std::process::exit(2);
        }
    }
}
