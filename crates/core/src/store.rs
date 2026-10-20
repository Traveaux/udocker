//! Stockage local dédupliqué sous <root>/.
//! Layout Phase 1 (compatible esprit udocker, simplifié pour SQLite en Phase 2) :
//!   <root>/layers/sha256:<hex>      blobs bruts
//!   <root>/images/<registry>/<repo_path>/<tag>.json   métadonnée image
//!   <root>/repos/ / <root>/containers/  réservés Phase 2

use crate::errors::CoreError;
use crate::reference::ImageRef;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageMeta {
    pub reference: String,
    pub registry: String,
    pub repository: String,
    pub tag: String,
    pub manifest_digest: Option<String>,
    pub config_digest: String,
    pub layers: Vec<String>,
    pub platform_os: String,
    pub platform_arch: String,
}

#[derive(Debug, Clone)]
pub struct StoredImage {
    pub meta: ImageMeta,
    pub meta_path: std::path::PathBuf,
}

#[derive(Debug, Clone)]
pub struct Store {
    pub root: std::path::PathBuf,
}

impl Store {
    pub fn new(root: std::path::PathBuf) -> Self {
        Self { root }
    }

    pub fn layers_dir(&self) -> std::path::PathBuf {
        self.root.join("layers")
    }

    pub fn images_dir(&self) -> std::path::PathBuf {
        self.root.join("images")
    }

    pub fn ensure_dirs(&self) -> Result<(), CoreError> {
        std::fs::create_dir_all(self.layers_dir())?;
        std::fs::create_dir_all(self.images_dir())?;
        Ok(())
    }

    pub fn blob_path(&self, digest: &str) -> std::path::PathBuf {
        // Remplace ':' pour rester portable (sha256_<hex>).
        self.layers_dir().join(digest.replace(':', "_"))
    }

    pub fn has_blob(&self, digest: &str) -> bool {
        self.blob_path(digest).exists()
    }

    fn meta_path_for(&self, image: &ImageRef) -> std::path::PathBuf {
        self.images_dir()
            .join(&image.registry)
            .join(&image.repository)
            .join(format!("{}.json", sanitize_tag(&image.tag)))
    }

    fn config_path_for(&self, image: &ImageRef) -> std::path::PathBuf {
        self.images_dir()
            .join(&image.registry)
            .join(&image.repository)
            .join(format!("{}.config.json", sanitize_tag(&image.tag)))
    }

    /// Recopie lisible du blob config (pour create/start du démon).
    pub fn save_config_json(
        &self,
        image: &ImageRef,
        bytes: &[u8],
    ) -> Result<std::path::PathBuf, CoreError> {
        let path = self.config_path_for(image);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, bytes)?;
        Ok(path)
    }

    pub fn load_config(&self, image: &ImageRef) -> Option<crate::image_config::ImageConfig> {
        let bytes = std::fs::read(self.config_path_for(image)).ok()?;
        crate::image_config::ImageConfig::from_blob_json(&bytes).ok()
    }

    pub fn save_image(&self, image: &ImageRef, meta: ImageMeta) -> Result<StoredImage, CoreError> {
        let path = self.meta_path_for(image);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(&meta)?;
        std::fs::write(&path, json)?;
        Ok(StoredImage {
            meta,
            meta_path: path,
        })
    }

    pub fn load_image(&self, image: &ImageRef) -> Result<Option<StoredImage>, CoreError> {
        let path = self.meta_path_for(image);
        if !path.exists() {
            return Ok(None);
        }
        let data = std::fs::read(&path)?;
        let meta: ImageMeta = serde_json::from_slice(&data)?;
        Ok(Some(StoredImage {
            meta,
            meta_path: path,
        }))
    }

    /// Liste toutes les images connues (scan des *.json).
    pub fn list_images(&self) -> Result<Vec<StoredImage>, CoreError> {
        let mut out = Vec::new();
        let base = self.images_dir();
        if !base.exists() {
            return Ok(out);
        }
        visit_json(&base, &mut out)?;
        out.sort_by(|a, b| a.meta.reference.cmp(&b.meta.reference));
        Ok(out)
    }
}

fn visit_json(dir: &std::path::Path, out: &mut Vec<StoredImage>) -> Result<(), CoreError> {
    for entry in std::fs::read_dir(dir).map_err(CoreError::from)? {
        let entry = entry.map_err(CoreError::from)?;
        let path = entry.path();
        if path.is_dir() {
            visit_json(&path, out)?;
        } else if path.extension().and_then(|e| e.to_str()) == Some("json") {
            if let Ok(data) = std::fs::read(&path) {
                if let Ok(meta) = serde_json::from_slice::<ImageMeta>(&data) {
                    out.push(StoredImage {
                        meta,
                        meta_path: path,
                    });
                }
            }
        }
    }
    Ok(())
}

fn sanitize_tag(tag: &str) -> String {
    tag.chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blob_path_replaces_colon() {
        let s = Store::new("/tmp/x".into());
        assert!(s.blob_path("sha256:abc").ends_with("sha256_abc"));
    }
}
