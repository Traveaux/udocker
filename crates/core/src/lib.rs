//! rudocker-core : registry OCI, stockage dédupliqué, extraction layers.
//! Dérivé des concepts udocker (Apache-2.0, indigo-dc) réécrit en Rust.

pub mod busybox;
pub mod container;
pub mod errors;
pub mod extract;
pub mod image_config;
pub mod net;
pub mod pull;
pub mod reference;
pub mod registry;
pub mod store;

pub use container::{generate_id, ContainerSpec};
pub use errors::CoreError;
pub use extract::{extract_gzip_layer, extract_layer, WhiteoutAction};
pub use reference::{ImageRef, Platform};
pub use registry::{ProgressEvent, RegistryClient};
pub use store::Store;

/// Répertoire racine par défaut : ~/.rudocker (surchargé par RUDOCKER_DIR / --repo).
pub fn default_root() -> std::path::PathBuf {
    if let Ok(dir) = std::env::var("RUDOCKER_DIR") {
        return std::path::PathBuf::from(dir);
    }
    dirs::home_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join(".rudocker")
}
