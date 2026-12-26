//! rudocker-runtime : backends d'exécution + détection hôte (doctor).
//! Choix auto : Proot préféré (demande utilisateur), sinon meilleur backend userns dispo.
//! Fonctionne même avec très peu de permissions (dégradé expliqué par doctor).

pub mod backend;
pub mod bwrap;
pub mod detect;
pub mod direct;
pub mod native;
pub mod oci;
pub mod procutil;
pub mod proot;
pub mod tier;

pub use backend::{BackendKind, ExecutionBackend};
pub use detect::{detect_environment, pick_backend, BinaryStatus, EnvReport};
pub use tier::{FeatureMatrix, Support, Tier, TierReport};

/// PIDs vivants d'un conteneur (helper proot, natif ou direct) rattachés à
/// `rootfs`. Utilisé pour ps/stop/anti-doublon/verrou de prune.
pub fn container_pids(rootfs: &std::path::Path) -> Vec<u32> {
    let mut out = proot::pids_for_rootfs(rootfs);
    let dir = rootfs
        .parent()
        .unwrap_or(rootfs)
        .to_string_lossy()
        .to_string();
    let prefix = format!("{dir}/");
    let Ok(entries) = std::fs::read_dir("/proc") else {
        out.sort_unstable();
        out.dedup();
        return out;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(cmdline) = std::fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        let args: Vec<&[u8]> = cmdline.split(|b| *b == 0).collect();
        let is_helper = args
            .iter()
            .any(|a| *a == b"__internal-init" || *a == b"__direct-exec");
        if !is_helper {
            continue;
        }
        let spec_under_dir = args.iter().any(|a| {
            std::str::from_utf8(a)
                .map(|s| s.starts_with(&prefix))
                .unwrap_or(false)
        });
        if !spec_under_dir {
            continue;
        }
        if let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) {
            let zombie = stat
                .rsplit_once(") ")
                .and_then(|(_, rest)| rest.split_whitespace().next())
                .map(|s| s == "Z")
                .unwrap_or(false);
            if zombie {
                continue;
            }
        }
        if let Ok(pid) = name.parse::<u32>() {
            out.push(pid);
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// Premier PID vivant rattaché au rootfs.
pub fn container_pid(rootfs: &std::path::Path) -> Option<u32> {
    container_pids(rootfs).into_iter().next()
}
