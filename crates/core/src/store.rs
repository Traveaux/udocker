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

    /// Rootfs extrait d'une image (`<root>/extracted/...`).
    pub fn extracted_path(&self, meta: &ImageMeta) -> std::path::PathBuf {
        crate::container::extracted_dir(
            &self.root,
            &ImageRef {
                registry: meta.registry.clone(),
                repository: meta.repository.clone(),
                tag: meta.tag.clone(),
                digest: None,
            },
            &meta.platform_os,
            &meta.platform_arch,
        )
    }

    /// Vérifie que le rootfs extrait existe et le reconstruit depuis les
    /// blobs (`<root>/layers/`) si besoin. Permet de purger `extracted/`
    /// sans perdre la possibilité de créer un conteneur.
    pub fn ensure_extracted(&self, meta: &ImageMeta) -> Result<std::path::PathBuf, CoreError> {
        let dest = self.extracted_path(meta);
        if dest.is_dir() {
            return Ok(dest);
        }
        if meta.layers.is_empty() {
            return Err(CoreError::Io(format!(
                "image {} : aucune couche, extraction impossible",
                meta.reference
            )));
        }
        std::fs::create_dir_all(&dest)?;
        for digest in &meta.layers {
            let blob = self.blob_path(digest);
            if !blob.is_file() {
                return Err(CoreError::Io(format!(
                    "couche {digest} absente de {} (re-pull nécessaire)",
                    self.layers_dir().display()
                )));
            }
            if is_gzip(&blob) {
                crate::extract::extract_gzip_layer(&blob, &dest)?;
            } else {
                crate::extract::extract_layer(&blob, &dest)?;
            }
        }
        Ok(dest)
    }
}

/// Vrai si le fichier commence par la magic gzip.
fn is_gzip(path: &std::path::Path) -> bool {
    use std::io::Read;
    let mut magic = [0u8; 2];
    std::fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut magic))
        .map(|_| magic == [0x1f, 0x8b])
        .unwrap_or(false)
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

    #[test]
    fn extracted_reconstruit_depuis_les_blobs() {
        use sha2::Digest;
        let root = std::env::temp_dir().join(format!("rudocker-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = Store::new(root.clone());
        store.ensure_dirs().unwrap();

        // Couche gzip contenant /hello.
        let mut tar_bytes = Vec::new();
        {
            let enc = flate2::write::GzEncoder::new(&mut tar_bytes, flate2::Compression::default());
            let mut builder = tar::Builder::new(enc);
            let data = b"hi-store";
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_path("hello").unwrap();
            header.set_cksum();
            builder
                .append_data(&mut header, "hello", &data[..])
                .unwrap();
            builder.into_inner().unwrap().finish().unwrap();
        }
        let mut hasher = sha2::Sha256::new();
        hasher.update(&tar_bytes);
        let digest = format!("sha256:{}", hex::encode(hasher.finalize()));
        std::fs::write(store.blob_path(&digest), &tar_bytes).unwrap();

        let meta = ImageMeta {
            reference: "demo/app:latest".into(),
            registry: "registry-1.docker.io".into(),
            repository: "demo/app".into(),
            tag: "latest".into(),
            manifest_digest: None,
            config_digest: "sha256:none".into(),
            layers: vec![digest.clone()],
            platform_os: "linux".into(),
            platform_arch: "arm64".into(),
        };

        // 1. Reconstruction initiale.
        let dest = store.ensure_extracted(&meta).unwrap();
        assert!(dest.join("hello").is_file());

        // 2. Après purge, reconstruction à la demande.
        std::fs::remove_dir_all(&dest).unwrap();
        assert!(!dest.exists());
        let dest = store.ensure_extracted(&meta).unwrap();
        assert!(dest.join("hello").is_file());
        assert_eq!(std::fs::read(dest.join("hello")).unwrap(), b"hi-store");

        let _ = std::fs::remove_dir_all(&root);
    }
}
