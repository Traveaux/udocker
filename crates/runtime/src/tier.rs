//! Paliers de capacités (tiers) et choix du backend.
//!
//! L'objectif est de garantir le même contrat de haut niveau (images, démon,
//! API Docker, supervision) à tous les niveaux de privilèges, en descendant
//! d'un palier dès qu'une primitive noyau n'est pas disponible — sans jamais
//! tenter de contourner une restriction (pas de setuid, pas d'évasion de
//! namespaces, pas de root simulé par escalade).
//!
//! | Palier | Mode | Backend | Isolation |
//! |---|---|---|---|
//! | 0 | `direct` | direct | aucune isolation noyau (exécution rootfs directe) |
//! | 1 | `proot` | proot | traduction de chemins userspace (ptrace) |
//! | 2 | `userns` | native | user + mount + PID + UTS/IPC namespaces |
//! | 3 | `userns_cgroup` | native | palier 2 + cgroups v2 délégués (limites dures) |
//! | 4 | `root` | native | euid 0 + CAP_SYS_ADMIN (namespaces, mounts, cgroups, ports <1024) |

use crate::backend::BackendKind;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Palier de capacités, du plus contraint (0) au plus privilégié (4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Tier {
    /// Aucun privilège, ni proot ni user namespaces : exécution directe dégradée.
    #[serde(rename = "direct")]
    Direct = 0,
    /// Traduction de chemins userspace par proot (ptrace), sans privilèges.
    #[serde(rename = "proot")]
    Proot = 1,
    /// User namespaces unprivilégiés + namespaces mount/PID/UTS/IPC (natif).
    #[serde(rename = "userns")]
    UserNs = 2,
    /// Palier 2 + cgroups v2 délégués pour les limites dures.
    #[serde(rename = "userns_cgroup")]
    UserNsCgroup = 3,
    /// euid 0 avec CAP_SYS_ADMIN : conteneur natif complet.
    #[serde(rename = "root")]
    Root = 4,
}

impl Tier {
    pub const ALL: [Tier; 5] = [
        Tier::Direct,
        Tier::Proot,
        Tier::UserNs,
        Tier::UserNsCgroup,
        Tier::Root,
    ];

    pub fn number(self) -> u8 {
        self as u8
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Proot => "proot",
            Self::UserNs => "userns",
            Self::UserNsCgroup => "userns_cgroup",
            Self::Root => "root",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Direct => "palier 0 — direct (sans privilège, sans proot/userns)",
            Self::Proot => "palier 1 — proot (ptrace userspace, sans privilège)",
            Self::UserNs => "palier 2 — user namespaces (natif embarqué)",
            Self::UserNsCgroup => "palier 3 — userns + cgroups v2 délégués",
            Self::Root => "palier 4 — root complet (euid 0 + CAP_SYS_ADMIN)",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Direct => {
                "exécution directe du rootfs (loader invité / binaire statique) ; \
                 aucune isolation noyau : les chemins absolus de l'invité voient l'hôte"
            }
            Self::Proot => {
                "proot traduit les chemins en espace utilisateur (ptrace) ; \
                 rootfs isolé logiciellement, pas de namespaces ni de cgroups"
            }
            Self::UserNs => {
                "ordonnanceur natif rudocker : user namespace (uid 0 → euid), \
                 mount + pivot_root, PID/UTS/IPC namespaces ; réseau hôte"
            }
            Self::UserNsCgroup => {
                "comme le palier 2, avec limites mémoire/CPU/PIDs via cgroups v2 \
                 délégués par l'utilisateur"
            }
            Self::Root => {
                "ordonnanceur natif sans user namespace, capabilities complètes : \
                 montages, cgroups, ports <1024, setuid dans le conteneur"
            }
        }
    }

    pub fn backend(self) -> BackendKind {
        match self {
            Self::Direct => BackendKind::Direct,
            Self::Proot => BackendKind::Proot,
            Self::UserNs | Self::UserNsCgroup | Self::Root => BackendKind::Native,
        }
    }
}

impl std::fmt::Display for Tier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.number(), self.id())
    }
}

/// Support d'une fonctionnalité selon le palier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Support {
    /// Fourni par le noyau (namespaces, cgroups, mounts).
    Kernel,
    /// Émulé en espace utilisateur (proot/ptrace, proxy, etc.).
    Emulated,
    /// Dégradé : fonctionne avec des limites documentées.
    Degraded,
    /// Indisponible à ce palier (refus explicite, jamais de contournement).
    Unavailable,
}

/// Matrice des capacités effectives pour le palier sélectionné.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FeatureMatrix {
    /// Isolation du système de fichiers.
    pub filesystem_isolation: Support,
    /// Montages/binds (`-v`, volumes).
    pub binds: Support,
    /// Namespace PID (PID 1 dans le conteneur).
    pub pid_namespace: Support,
    /// Namespaces UTS/IPC (hostname, IPC SysV).
    pub uts_ipc: Support,
    /// Namespace utilisateur (uid 0 simulé sans root hôte).
    pub user_namespace: Support,
    /// Limites dures CPU/RAM/PIDs.
    pub hard_limits: Support,
    /// Copy-on-write overlayfs.
    pub overlay_cow: Support,
    /// Isolation réseau (netns + proxy userspace).
    pub network_isolation: Support,
    /// Ports hôte < 1024.
    pub low_ports: Support,
    /// Surface API Docker (démon, images, conteneurs, logs, stats, events).
    pub docker_api: Support,
}

impl FeatureMatrix {
    pub fn for_tier(tier: Tier, overlay_available: bool, cgroup_v2: bool) -> Self {
        let fs = match tier {
            Tier::Direct => Support::Degraded,
            Tier::Proot => Support::Emulated,
            Tier::UserNs | Tier::UserNsCgroup | Tier::Root => Support::Kernel,
        };
        let binds = match tier {
            Tier::Direct => Support::Unavailable,
            Tier::Proot => Support::Emulated,
            Tier::UserNs | Tier::UserNsCgroup | Tier::Root => Support::Kernel,
        };
        let ns = match tier {
            Tier::Direct | Tier::Proot => Support::Unavailable,
            Tier::UserNs => Support::Kernel,
            Tier::UserNsCgroup => Support::Kernel,
            Tier::Root => Support::Kernel,
        };
        let hard_limits = match tier {
            Tier::UserNsCgroup => Support::Kernel,
            Tier::Root if cgroup_v2 => Support::Kernel,
            Tier::Root => Support::Degraded,
            _ => Support::Degraded,
        };
        let overlay = match tier {
            Tier::Root if overlay_available => Support::Kernel,
            _ => Support::Degraded,
        };
        let low_ports = match tier {
            Tier::Root => Support::Kernel,
            _ => Support::Unavailable,
        };
        Self {
            filesystem_isolation: fs,
            binds,
            pid_namespace: ns,
            uts_ipc: ns,
            user_namespace: match tier {
                Tier::UserNs | Tier::UserNsCgroup => Support::Kernel,
                Tier::Root => Support::Unavailable,
                _ => Support::Unavailable,
            },
            hard_limits,
            overlay_cow: overlay,
            // Aucun backend n'expose encore de netns : le réseau reste celui
            // de l'hôte (les ports sont vérifiés pour éviter les collisions).
            network_isolation: Support::Unavailable,
            low_ports,
            docker_api: Support::Kernel,
        }
    }
}

/// Capacités brutes détectées sur l'hôte.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Capabilities {
    pub euid: u32,
    pub root: bool,
    pub cap_sys_admin: bool,
    pub userns_max: Option<u64>,
    pub userns_enabled: bool,
    /// Test réel `unshare(CLONE_NEWUSER)` (les politiques seccomp peuvent
    /// refuser malgré un max_user_namespaces > 0).
    pub userns_probe: bool,
    pub proot: bool,
    pub proot_embedded: bool,
    pub bwrap: bool,
    pub crun: bool,
    pub runc: bool,
    pub youki: bool,
    pub cgroup_v2: bool,
    pub cgroup_delegated: bool,
    pub overlayfs: bool,
    pub fuse_overlayfs: bool,
    pub subuid: bool,
    pub subgid: bool,
    pub slirp4netns: bool,
    pub pasta: bool,
}

/// Informations publiques sur un palier (pour `doctor` / JSON).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TierInfo {
    pub tier: Tier,
    pub number: u8,
    pub id: String,
    pub label: String,
    pub description: String,
    pub backend: String,
    pub available: bool,
    pub active: bool,
}

/// Rapport complet de sélection de palier.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TierReport {
    /// Palier le plus élevé utilisable sur cet hôte.
    pub selected: Tier,
    /// Backend choisi par défaut pour ce palier.
    pub active_backend: BackendKind,
    pub reason: String,
    pub capabilities: Capabilities,
    pub features: FeatureMatrix,
    pub tiers: Vec<TierInfo>,
    pub warnings: Vec<String>,
}

/// Classe les capacités en palier. Fonction pure, testable.
pub fn classify(caps: &Capabilities) -> Tier {
    if caps.root && caps.cap_sys_admin {
        return Tier::Root;
    }
    let userns = caps.userns_enabled && caps.userns_probe;
    if userns && caps.cgroup_delegated {
        return Tier::UserNsCgroup;
    }
    if userns {
        return Tier::UserNs;
    }
    if caps.proot || caps.proot_embedded {
        return Tier::Proot;
    }
    Tier::Direct
}

/// Détecte les capacités réelles de l'hôte.
pub fn detect_capabilities(root: &Path) -> Capabilities {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let euid = parse_status_uid(&status).unwrap_or_else(|| {
        // SAFETY: geteuid() n'a pas de précondition.
        unsafe { libc::geteuid() }
    });
    let cap_sys_admin = cap_effective(&status, 21);
    let userns_max = std::fs::read_to_string("/proc/sys/user/max_user_namespaces")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok());
    let userns_max_ok = userns_max.map(|v| v > 0).unwrap_or(false);
    let probe = if userns_max_ok {
        probe_unshare_userns()
    } else {
        false
    };
    let proot_embedded = crate::proot::embedded_path(root).is_file();
    let proot = crate::proot::find_proot(root).is_some();
    let cgroup_v2 = Path::new("/sys/fs/cgroup/cgroup.controllers").exists();
    let overlayfs = std::fs::read_to_string("/proc/filesystems")
        .map(|s| s.lines().any(|l| l.contains("overlay")))
        .unwrap_or(false);
    let cgroup_delegated = cgroup_v2 && cgroup_delegation_probe();
    Capabilities {
        euid,
        root: euid == 0,
        cap_sys_admin,
        userns_max,
        userns_enabled: userns_max_ok,
        userns_probe: probe,
        proot,
        proot_embedded,
        bwrap: which("bwrap").is_some(),
        crun: which("crun").is_some(),
        runc: which("runc").is_some(),
        youki: which("youki").is_some(),
        cgroup_v2,
        cgroup_delegated,
        overlayfs,
        fuse_overlayfs: which("fuse-overlayfs").is_some(),
        subuid: crate::oci::subuid_range().is_some(),
        subgid: crate::oci::subgid_range().is_some(),
        slirp4netns: which("slirp4netns").is_some(),
        pasta: which("pasta").is_some(),
    }
}

fn parse_status_uid(status: &str) -> Option<u32> {
    status.lines().find_map(|l| {
        l.strip_prefix("Uid:")
            .and_then(|r| r.split_whitespace().next())
            .and_then(|v| v.parse().ok())
    })
}

/// Vrai si la capability effective `bit` (index depuis 0) est présente.
fn cap_effective(status: &str, bit: u32) -> bool {
    status
        .lines()
        .find_map(|l| l.strip_prefix("CapEff:"))
        .and_then(|v| u64::from_str_radix(v.trim(), 16).ok())
        .map(|mask| (mask >> bit) & 1 == 1)
        .unwrap_or(false)
}

/// Test réel du user namespace dans un processus enfant (aucun état hérité).
fn probe_unshare_userns() -> bool {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: dans l'enfant on n'appelle que unshare/_exit (async-signal-safe).
        unsafe {
            let pid = libc::fork();
            if pid < 0 {
                return false;
            }
            if pid == 0 {
                let rc = libc::unshare(libc::CLONE_NEWUSER);
                libc::_exit(if rc == 0 { 0 } else { 1 });
            }
            let mut status = 0;
            if libc::waitpid(pid, &mut status, 0) < 0 {
                return false;
            }
            libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Le sous-arbre cgroup de l'utilisateur est-il délégué (création possible) ?
fn cgroup_delegation_probe() -> bool {
    let Ok(cg) = std::fs::read_to_string("/proc/self/cgroup") else {
        return false;
    };
    let Some(path) = cg
        .lines()
        .next()
        .and_then(|l| l.rsplit_once(':'))
        .map(|(_, p)| p.trim())
    else {
        return false;
    };
    if path.is_empty() {
        return false;
    }
    let scope = Path::new("/sys/fs/cgroup").join(path.trim_start_matches('/'));
    let probe = scope.join(format!("rudocker-probe-{}", std::process::id()));
    if std::fs::create_dir(&probe).is_err() {
        return false;
    }
    // Un répertoire créé ne suffit pas : les contrôleurs doivent être
    // réellement délégués (fichiers présents et inscriptibles). Sinon les
    // limites dures ne s'appliquent pas et le palier reste « userns ».
    let mut usable = false;
    for file in ["memory.max", "cpu.max", "pids.max"] {
        let p = probe.join(file);
        if p.exists() && std::fs::write(&p, "max").is_ok() {
            usable = true;
        }
    }
    let _ = std::fs::remove_dir(&probe);
    usable
}

fn which(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths).find_map(|dir| {
            let p = dir.join(name);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(md) = std::fs::metadata(&p) {
                    if md.is_file() && md.permissions().mode() & 0o111 != 0 {
                        return Some(p);
                    }
                }
                None
            }
            #[cfg(not(unix))]
            {
                p.is_file().then_some(p)
            }
        })
    })
}

/// Détecte le palier sélectionné et construit le rapport.
pub fn detect(root: &Path) -> TierReport {
    let caps = detect_capabilities(root);
    let selected = classify(&caps);
    let features = FeatureMatrix::for_tier(selected, caps.overlayfs, caps.cgroup_v2);
    let active_backend = selected.backend();
    let reason = match selected {
        Tier::Root => "euid 0 + CAP_SYS_ADMIN : backend natif complet (sans userns)".to_string(),
        Tier::UserNsCgroup => {
            "user namespaces et cgroups v2 délégués : backend natif userns + limites dures"
                .to_string()
        }
        Tier::UserNs => {
            "user namespaces actifs (sonde unshare OK) : backend natif userns".to_string()
        }
        Tier::Proot => "user namespaces indisponibles, proot présent : backend proot".to_string(),
        Tier::Direct => {
            "ni root, ni userns, ni proot : repli direct (palier 0, isolation dégradée)".to_string()
        }
    };
    let mut warnings = Vec::new();
    match selected {
        Tier::Direct => warnings.push(
            "palier 0 (direct) : aucune isolation noyau du système de fichiers ; \
             installez proot ou activez les user namespaces pour un palier supérieur"
                .to_string(),
        ),
        Tier::Proot => warnings.push(
            "palier 1 (proot) : isolation par traduction de chemins sans namespaces ; \
             pas de limites cgroups ni de PID namespace"
                .to_string(),
        ),
        Tier::UserNs => warnings.push(
            "palier 2 (userns) : limites CPU/RAM/PIDs seulement logicielles (cgroups non délégués)"
                .to_string(),
        ),
        _ => {}
    }
    if !caps.userns_probe && caps.userns_max.map(|v| v > 0).unwrap_or(false) {
        warnings.push(
            "max_user_namespaces > 0 mais la sonde unshare(CLONE_NEWUSER) a échoué \
             (politique seccomp ou restriction du conteneur hôte)"
                .to_string(),
        );
    }
    if !caps.cap_sys_admin && caps.root {
        warnings.push(
            "euid 0 sans CAP_SYS_ADMIN : palier root non accordé, repli sur les paliers inférieurs"
                .to_string(),
        );
    }
    let tiers = Tier::ALL
        .iter()
        .map(|t| {
            let available = match t {
                Tier::Direct => true,
                Tier::Proot => caps.proot || caps.proot_embedded,
                Tier::UserNs => caps.userns_enabled && caps.userns_probe,
                Tier::UserNsCgroup => {
                    caps.userns_enabled && caps.userns_probe && caps.cgroup_delegated
                }
                Tier::Root => caps.root && caps.cap_sys_admin,
            };
            TierInfo {
                tier: *t,
                number: t.number(),
                id: t.id().to_string(),
                label: t.label().to_string(),
                description: t.description().to_string(),
                backend: t.backend().to_string(),
                available,
                active: *t == selected,
            }
        })
        .collect();
    TierReport {
        selected,
        active_backend,
        reason,
        capabilities: caps,
        features,
        tiers,
        warnings,
    }
}

/// Résout un backend demandé (ou `auto`) en (palier, nom de backend).
///
/// Un backend explicite n'est accepté que s'il est réellement disponible :
/// aucun repli silencieux vers un autre backend, aucune escalade.
pub fn resolve(root: &Path, requested: &str) -> Result<(Tier, BackendKind), String> {
    let report = detect(root);
    let caps = &report.capabilities;
    let req = requested.to_lowercase();
    match req.as_str() {
        "" | "auto" => Ok((report.selected, report.active_backend)),
        "direct" | "tier0" => Ok((Tier::Direct, BackendKind::Direct)),
        "proot" | "p1" | "p2" => {
            if caps.proot || caps.proot_embedded {
                Ok((Tier::Proot, BackendKind::Proot))
            } else {
                Err("backend proot demandé mais introuvable : `rudocker setup --install-proot`".into())
            }
        }
        "native" | "rnative" => match report.selected {
            Tier::Root | Tier::UserNs | Tier::UserNsCgroup => Ok((report.selected, BackendKind::Native)),
            _ => Err(format!(
                "backend native indisponible : il faut euid 0 + CAP_SYS_ADMIN ou des user namespaces actifs (palier actuel : {})",
                report.selected
            )),
        },
        "bwrap" | "bubblewrap" => {
            if caps.bwrap && caps.userns_probe {
                Ok((report.selected, BackendKind::Bwrap))
            } else {
                Err("backend bwrap indisponible (binaire ou user namespaces manquant)".into())
            }
        }
        "crun" | "runc" | "youki" => {
            let ok = match req.as_str() {
                "crun" => caps.crun,
                "runc" => caps.runc,
                _ => caps.youki,
            };
            if ok && caps.userns_probe {
                match req.as_str() {
                    "crun" => Ok((report.selected, BackendKind::Crun)),
                    "runc" => Ok((report.selected, BackendKind::Runc)),
                    _ => Ok((report.selected, BackendKind::Youki)),
                }
            } else {
                Err(format!("backend {req} indisponible (binaire ou user namespaces manquant)"))
            }
        }
        other => Err(format!(
            "backend inconnu '{other}' (auto|native|direct|proot|bwrap|crun|runc|youki)"
        )),
    }
}

/// Vrai si l'hôte peut ouvrir les ports privilégiés (<1024).
pub fn can_bind_low_ports() -> bool {
    // SAFETY: geteuid() n'a pas de précondition.
    unsafe { libc::geteuid() == 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps() -> Capabilities {
        Capabilities {
            euid: 1000,
            root: false,
            cap_sys_admin: false,
            userns_max: Some(1000),
            userns_enabled: true,
            userns_probe: true,
            proot: false,
            proot_embedded: false,
            bwrap: false,
            crun: false,
            runc: false,
            youki: false,
            cgroup_v2: true,
            cgroup_delegated: false,
            overlayfs: true,
            fuse_overlayfs: false,
            subuid: false,
            subgid: false,
            slirp4netns: false,
            pasta: false,
        }
    }

    #[test]
    fn classement_des_paliers() {
        let mut c = caps();
        assert_eq!(classify(&c), Tier::UserNs);
        c.cgroup_delegated = true;
        assert_eq!(classify(&c), Tier::UserNsCgroup);
        c.userns_probe = false;
        c.proot = true;
        assert_eq!(classify(&c), Tier::Proot);
        c.proot = false;
        assert_eq!(classify(&c), Tier::Direct);
        let mut r = caps();
        r.euid = 0;
        r.root = true;
        r.cap_sys_admin = true;
        assert_eq!(classify(&r), Tier::Root);
        r.cap_sys_admin = false;
        r.cgroup_delegated = true;
        assert_eq!(classify(&r), Tier::UserNsCgroup); // cgroups délégués + userns
    }

    #[test]
    fn root_sans_cap_sys_admin_ne_casse_pas_le_palier() {
        let mut c = caps();
        c.root = true;
        c.cap_sys_admin = false;
        c.cgroup_delegated = false;
        assert_eq!(classify(&c), Tier::UserNs);
    }

    #[test]
    fn matrice_des_capacites_honnete() {
        let direct = FeatureMatrix::for_tier(Tier::Direct, true, true);
        assert_eq!(direct.filesystem_isolation, Support::Degraded);
        assert_eq!(direct.binds, Support::Unavailable);
        assert_eq!(direct.pid_namespace, Support::Unavailable);
        assert_eq!(direct.low_ports, Support::Unavailable);
        assert_eq!(direct.docker_api, Support::Kernel);

        let proot = FeatureMatrix::for_tier(Tier::Proot, true, true);
        assert_eq!(proot.filesystem_isolation, Support::Emulated);
        assert_eq!(proot.binds, Support::Emulated);
        assert_eq!(proot.hard_limits, Support::Degraded);

        let root = FeatureMatrix::for_tier(Tier::Root, true, true);
        assert_eq!(root.filesystem_isolation, Support::Kernel);
        assert_eq!(root.hard_limits, Support::Kernel);
        assert_eq!(root.low_ports, Support::Kernel);
        assert_eq!(root.overlay_cow, Support::Kernel);
        assert_eq!(root.network_isolation, Support::Unavailable);
    }

    #[test]
    fn backends_par_palier() {
        assert_eq!(Tier::Direct.backend(), BackendKind::Direct);
        assert_eq!(Tier::Proot.backend(), BackendKind::Proot);
        assert_eq!(Tier::UserNs.backend(), BackendKind::Native);
        assert_eq!(Tier::UserNsCgroup.backend(), BackendKind::Native);
        assert_eq!(Tier::Root.backend(), BackendKind::Native);
    }

    #[test]
    fn ids_json_stables() {
        for t in Tier::ALL {
            let j = serde_json::to_string(&t).unwrap();
            assert_eq!(j, format!("\"{}\"", t.id()));
            let back: Tier = serde_json::from_str(&j).unwrap();
            assert_eq!(back, t);
        }
    }
}
