//! Commande `rudocker build` (Phase 7).

use anyhow::{Context, Result};
use rudocker_core::{ImageRef, Platform};
use std::path::{Path, PathBuf};

use crate::emit_json;

/// Enregistre une meta image dans SQLite (best-effort, comme pull).
pub(crate) fn index_image(root: &Path, meta: &rudocker_core::store::ImageMeta) {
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
}

pub(crate) async fn cmd_build(
    tag: Option<&str>,
    file: Option<&Path>,
    platform: &str,
    context: Option<&Path>,
    root: &Path,
    as_json: bool,
) -> Result<()> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let context = context.map(Path::to_path_buf).unwrap_or(cwd);
    let dockerfile = file
        .map(Path::to_path_buf)
        .unwrap_or_else(|| context.join("Dockerfile"));
    let plat: Platform = platform.parse().context("platform invalide (os/arch)")?;
    // Tag défaut : nom du dossier de contexte en minuscules.
    let tag_str = match tag {
        Some(t) => t.to_string(),
        None => {
            let name = context
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("build")
                .to_lowercase();
            format!("{name}:latest")
        }
    };
    let img = ImageRef::parse(&tag_str).context("tag invalide")?;
    if !as_json {
        eprintln!("build {} (contexte {})", img, context.display());
    }
    let built = rudocker_build::build(root, &dockerfile, &context, &img, &plat, |msg| {
        if !as_json {
            eprintln!("  {msg}");
        }
    })
    .await
    .map_err(|e| anyhow::anyhow!("{e}"))?;
    // Index SQLite.
    let store = rudocker_core::store::Store::new(root.to_path_buf());
    if let Some(stored) = store.load_image(&img)? {
        index_image(root, &stored.meta);
    }
    if as_json {
        emit_json(&serde_json::json!({
            "reference": built.reference,
            "config": built.config_digest,
            "layers": built.layers,
            "rootfs": built.rootfs,
        }));
    } else {
        println!("image {} construite", built.reference);
    }
    Ok(())
}
