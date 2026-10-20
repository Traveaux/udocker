//! Détection environnement hôte pour `rudocker doctor`.
//! Sources : /proc/sys/user/max_user_namespaces, /sys/fs/cgroup, /proc/filesystems,
//! PATH des binaires, ~/.rudocker/bin/proot embarqué.

use crate::backend::BackendKind;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BinaryStatus {
    pub name: String,
    pub found: bool,
    pub path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnvReport {
    pub kernel: String,
    pub arch: String,
    pub distro: String,
    pub userns_max: Option<u64>,
    pub userns_enabled: bool,
    pub cgroup_v2: bool,
    pub overlayfs: bool,
    pub binaries: BTreeMap<String, BinaryStatus>,
    pub proot_embedded: bool,
    pub proot_embedded_path: Option<String>,
    pub best_backend: Option<BackendKind>,
    pub best_reason: String,
    pub warnings: Vec<String>,
}

fn read_first_line(path: &str) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| s.lines().next().map(|l| l.trim().to_string()))
        .filter(|l| !l.is_empty())
}

fn which(name: &str) -> Option<String> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths).find_map(|dir| {
            let p = dir.join(name);
            if p.is_file() {
                // Vérifie exécutable (unix).
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if let Ok(md) = std::fs::metadata(&p) {
                        if md.permissions().mode() & 0o111 != 0 {
                            return Some(p.to_string_lossy().to_string());
                        }
                    }
                    return None;
                }
                #[cfg(not(unix))]
                return Some(p.to_string_lossy().to_string());
            }
            None
        })
    })
}

fn distro_name() -> String {
    read_first_line("/etc/os-release")
        .and_then(|_| {
            std::fs::read_to_string("/etc/os-release")
                .ok()
                .and_then(|s| {
                    for line in s.lines() {
                        if let Some(v) = line.strip_prefix("PRETTY_NAME=") {
                            return Some(v.trim_matches('"').to_string());
                        }
                    }
                    None
                })
        })
        .unwrap_or_else(|| "inconnue".to_string())
}

pub fn rudocker_bin_dir(root: &std::path::Path) -> PathBuf {
    root.join("bin")
}

/// Détecte l'environnement. `root` = ~/.rudocker (pour proot embarqué).
pub fn detect_environment(root: &std::path::Path) -> EnvReport {
    let kernel = read_first_line("/proc/version").unwrap_or_else(|| "inconnu".to_string());
    let arch = std::env::consts::ARCH.to_string();
    let distro = distro_name();

    let userns_max: Option<u64> =
        read_first_line("/proc/sys/user/max_user_namespaces").and_then(|s| s.parse().ok());
    let userns_enabled = userns_max.map(|v| v > 0).unwrap_or(false);

    // cgroup v2 : /sys/fs/cgroup/cgroup.controllers existe.
    let cgroup_v2 = std::path::Path::new("/sys/fs/cgroup/cgroup.controllers").exists();

    let overlayfs = std::fs::read_to_string("/proc/filesystems")
        .map(|s| {
            s.lines()
                .any(|l| l.trim_end() == "overlay" || l.contains("overlay"))
        })
        .unwrap_or(false);

    let mut binaries = BTreeMap::new();
    for name in [
        "proot",
        "fakechroot",
        "bwrap",
        "runc",
        "crun",
        "youki",
        "singularity",
        "slirp4netns",
        "pasta",
    ] {
        let path = which(name);
        binaries.insert(
            name.to_string(),
            BinaryStatus {
                name: name.to_string(),
                found: path.is_some(),
                path,
            },
        );
    }

    let embedded = rudocker_bin_dir(root).join("proot");
    let proot_embedded = embedded.is_file();
    let proot_embedded_path = if proot_embedded {
        Some(embedded.to_string_lossy().to_string())
    } else {
        None
    };

    let mut warnings = Vec::new();
    if !userns_enabled {
        warnings.push("user namespaces désactivés (max_user_namespaces=0 ou illisible) : backends runc/crun/bwrap indisponibles, proot recommandé".to_string());
    }
    if !cgroup_v2 {
        warnings.push("cgroups v2 non détectés : limites CPU/RAM seulement soft (watchdog), pas de contraintes kernel".to_string());
    }
    if !overlayfs {
        warnings.push("overlayfs non détecté dans /proc/filesystems : extraction par dossiers, pas de mounts overlay".to_string());
    }
    let proot_available = binaries.get("proot").map(|b| b.found).unwrap_or(false) || proot_embedded;
    if !proot_available {
        warnings.push("proot absent (ni PATH ni ~/.rudocker/bin/proot) : prévoyez l'installation embarquée pour tenir la priorité Proot".to_string());
    }

    let (best_backend, best_reason) = pick_backend_inner(userns_enabled, &binaries, proot_embedded);

    EnvReport {
        kernel,
        arch,
        distro,
        userns_max,
        userns_enabled,
        cgroup_v2,
        overlayfs,
        binaries,
        proot_embedded,
        proot_embedded_path,
        best_backend,
        best_reason,
        warnings,
    }
}

/// Logique de choix auto (testable) : Proot d'abord si dispo, sinon meilleur userns.
pub fn pick_backend(report: &EnvReport) -> (Option<BackendKind>, String) {
    pick_backend_inner(
        report.userns_enabled,
        &report.binaries,
        report.proot_embedded,
    )
}

fn pick_backend_inner(
    userns: bool,
    binaries: &BTreeMap<String, BinaryStatus>,
    proot_embedded: bool,
) -> (Option<BackendKind>, String) {
    let has = |n: &str| binaries.get(n).map(|b| b.found).unwrap_or(false);
    if has("proot") || proot_embedded {
        return (
            Some(BackendKind::Proot),
            "proot disponible (priorité utilisateur, sans namespaces)".to_string(),
        );
    }
    if userns {
        for (kind, bin) in [
            (BackendKind::Crun, "crun"),
            (BackendKind::Bwrap, "bwrap"),
            (BackendKind::Runc, "runc"),
            (BackendKind::Youki, "youki"),
        ] {
            if has(bin) {
                return (Some(kind), format!("{bin} disponible avec user namespaces"));
            }
        }
        if has("singularity") {
            return (
                Some(BackendKind::Singularity),
                "singularity externe avec userns".to_string(),
            );
        }
        if has("fakechroot") {
            return (
                Some(BackendKind::Fakechroot),
                "repli fakechroot (sans userns strict)".to_string(),
            );
        }
    } else if has("fakechroot") {
        return (
            Some(BackendKind::Fakechroot),
            "repli fakechroot (userns désactivés)".to_string(),
        );
    }
    (
        None,
        "aucun backend : installez proot embarqué (~/.rudocker/bin/proot) pour fonctionner avec très peu de permissions".to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bins(list: &[&str]) -> BTreeMap<String, BinaryStatus> {
        let mut m = BTreeMap::new();
        for n in [
            "proot",
            "fakechroot",
            "bwrap",
            "runc",
            "crun",
            "youki",
            "singularity",
        ] {
            m.insert(
                n.to_string(),
                BinaryStatus {
                    name: n.to_string(),
                    found: list.contains(&n),
                    path: None,
                },
            );
        }
        m
    }

    #[test]
    fn proot_prioritaire_meme_avec_userns() {
        let (b, _) = pick_backend_inner(true, &bins(&["proot", "crun", "bwrap"]), false);
        assert_eq!(b, Some(BackendKind::Proot));
    }

    #[test]
    fn fallback_crun_sans_proot() {
        let (b, _) = pick_backend_inner(true, &bins(&["crun", "bwrap"]), false);
        assert_eq!(b, Some(BackendKind::Crun));
    }

    #[test]
    fn aucun_backend_sans_rien() {
        let (b, _) = pick_backend_inner(false, &bins(&[]), false);
        assert_eq!(b, None);
    }
}
