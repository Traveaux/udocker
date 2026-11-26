//! Pull réutilisable (CLI + démon) : manifest → blobs vérifiés → meta → extraction.
//! La progression remonte via callback ; l'index SQLite reste au caller.
//! Le blob config est aussi parsé et recopié en `<tag>.config.json` pour create/start.

use crate::errors::CoreError;
use crate::image_config::ImageConfig;
use crate::reference::{ImageRef, Platform};
use crate::registry::RegistryClient;
use crate::store::{ImageMeta, Store};

#[derive(Debug, Clone)]
pub struct PulledImage {
    pub meta: ImageMeta,
    pub meta_path: std::path::PathBuf,
    pub config: ImageConfig,
    pub rootfs: std::path::PathBuf,
}

/// Exécute le pull complet. `on_progress` reçoit les événements registry.
pub async fn pull<F>(
    img: &ImageRef,
    plat: &Platform,
    root: &std::path::Path,
    mut on_progress: F,
) -> Result<PulledImage, CoreError>
where
    F: FnMut(crate::registry::ProgressEvent),
{
    let store = Store::new(root.to_path_buf());
    store.ensure_dirs()?;
    let client = RegistryClient::new(plat.clone())?;
    let resolved = client.fetch_resolved_manifest(img).await?;
    let mut digests: Vec<String> = vec![resolved.config_digest.clone()];
    for l in &resolved.layers {
        digests.push(l.digest.clone());
    }
    for digest in &digests {
        let dest = store.blob_path(digest);
        if store.has_blob(digest) {
            continue;
        }
        client
            .download_blob(img, digest, &dest, &mut on_progress)
            .await?;
    }
    let meta = ImageMeta {
        reference: img.to_string(),
        registry: img.registry.clone(),
        repository: img.repository.clone(),
        tag: img.tag.clone(),
        manifest_digest: resolved.manifest_digest.clone(),
        config_digest: resolved.config_digest.clone(),
        layers: resolved.layers.iter().map(|l| l.digest.clone()).collect(),
        platform_os: plat.os.clone(),
        platform_arch: plat.architecture.clone(),
    };
    let stored = store.save_image(img, meta.clone())?;
    // Recopie le blob config en JSON lisible pour create/start (best-effort).
    let config = match std::fs::read(store.blob_path(&resolved.config_digest)) {
        Ok(bytes) => {
            let cfg = ImageConfig::from_blob_json(&bytes).unwrap_or_default();
            let _ = store.save_config_json(img, &bytes);
            cfg
        }
        Err(_) => ImageConfig::default(),
    };
    let rootfs = crate::container::extracted_dir(root, img, &plat.os, &plat.architecture);
    std::fs::create_dir_all(&rootfs)?;
    for layer in &resolved.layers {
        let blob = store.blob_path(&layer.digest);
        crate::extract::extract_layer(&blob, &rootfs)?;
    }
    Ok(PulledImage {
        meta,
        meta_path: stored.meta_path,
        config,
        rootfs,
    })
}
