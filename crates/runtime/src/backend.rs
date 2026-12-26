use serde::{Deserialize, Serialize};

/// Backends supportés (ids stables pour config).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BackendKind {
    /// PRoot sans namespaces (traduction de chemins par ptrace).
    Proot,
    /// Ordonnanceur natif embarqué : namespaces + mounts (userns ou root).
    Native,
    /// Palier 0 : exécution directe sans namespaces ni proot (dégradé).
    Direct,
    /// Fakechroot optionnel.
    Fakechroot,
    /// Bubblewrap (userns).
    Bwrap,
    /// runc rootless (userns).
    Runc,
    /// crun rootless (userns).
    Crun,
    /// youki rootless (userns).
    Youki,
    /// Singularity externe si présent.
    Singularity,
}

impl std::fmt::Display for BackendKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::Proot => "proot",
            Self::Native => "native",
            Self::Direct => "direct",
            Self::Fakechroot => "fakechroot",
            Self::Bwrap => "bwrap",
            Self::Runc => "runc",
            Self::Crun => "crun",
            Self::Youki => "youki",
            Self::Singularity => "singularity",
        };
        write!(f, "{s}")
    }
}

impl std::str::FromStr for BackendKind {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "proot" | "p1" | "p2" => Ok(Self::Proot),
            "native" | "rnative" => Ok(Self::Native),
            "direct" | "tier0" => Ok(Self::Direct),
            "fakechroot" | "f1" | "f2" | "f3" | "f4" => Ok(Self::Fakechroot),
            "bwrap" | "bubblewrap" => Ok(Self::Bwrap),
            "runc" | "r1" | "r2" | "r3" => Ok(Self::Runc),
            "crun" => Ok(Self::Crun),
            "youki" => Ok(Self::Youki),
            "singularity" | "s1" => Ok(Self::Singularity),
            "auto" => Err("utiliser pick_backend() pour auto".to_string()),
            other => Err(format!("backend inconnu: {other}")),
        }
    }
}

/// Trait exécution (Phase 2+ : run réel. Phase 1 : détection seule).
pub trait ExecutionBackend: Send + Sync {
    fn kind(&self) -> BackendKind;
    fn available(&self) -> bool;
    fn reason(&self) -> String;
}
