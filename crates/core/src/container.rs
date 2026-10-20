//! Conteneurs Phase 2 : layout <root>/containers/<id>/{ROOT,container.json}.
//! Création = copie du rootfs extrait de l'image (layers déjà fusionnés).
//! Exécution sans namespaces via proot/bwrap (voir crate runtime).

use crate::errors::CoreError;
use crate::reference::ImageRef;
use serde::{Deserialize, Serialize};

/// Provenance d'un conteneur : permet de reconstruire son rootfs à la
/// demande (`rudocker restore`) après un purge.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ContainerSource {
    /// `image` (rootfs issu d'une image locale) ou `clone` (copie d'un
    /// autre conteneur).
    pub kind: String,
    /// Référence de l'image ou id du conteneur source.
    pub reference: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContainerSpec {
    pub id: String,
    pub name: Option<String>,
    pub image_reference: String,
    pub backend: String,
    pub created_at: i64,
    /// Provenance (absent sur les conteneurs créés avant cette version).
    #[serde(default)]
    pub source: Option<ContainerSource>,
}

pub fn containers_dir(root: &std::path::Path) -> std::path::PathBuf {
    root.join("containers")
}

pub fn container_dir(root: &std::path::Path, id: &str) -> std::path::PathBuf {
    containers_dir(root).join(id)
}

pub fn container_rootfs(root: &std::path::Path, id: &str) -> std::path::PathBuf {
    container_dir(root, id).join("ROOT")
}

pub fn extracted_dir(
    root: &std::path::Path,
    image: &ImageRef,
    os: &str,
    arch: &str,
) -> std::path::PathBuf {
    root.join("extracted")
        .join(&image.registry)
        .join(&image.repository)
        .join(format!("{}-{os}-{arch}", image.tag))
}

/// Génère un id conteneur (8 octets depuis /dev/urandom, repli temps+pid).
pub fn generate_id() -> String {
    let mut buf = [0u8; 8];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        if f.read_exact(&mut buf).is_ok() {
            return hex::encode(buf);
        }
    }
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{:016x}", t ^ (std::process::id() as u128))
}

/// Crée un conteneur : copie `src_rootfs` → `<root>/containers/<id>/ROOT` + écrit container.json.
pub fn create_container(
    root: &std::path::Path,
    id: &str,
    name: Option<&str>,
    image: &ImageRef,
    src_rootfs: &std::path::Path,
    backend: &str,
    source: Option<ContainerSource>,
) -> Result<ContainerSpec, CoreError> {
    if !src_rootfs.is_dir() {
        return Err(CoreError::Io(format!(
            "rootfs source absent (pull d'abord ?) : {}",
            src_rootfs.display()
        )));
    }
    let dest = container_rootfs(root, id);
    if dest.exists() {
        return Err(CoreError::Io(format!("conteneur {id} existe déjà")));
    }
    std::fs::create_dir_all(&dest)?;
    copy_dir_all(src_rootfs, &dest)?;
    let spec = ContainerSpec {
        id: id.to_string(),
        name: name.map(str::to_string),
        image_reference: image.to_string(),
        backend: backend.to_string(),
        created_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0),
        source,
    };
    let json = serde_json::to_string_pretty(&spec)?;
    std::fs::write(container_dir(root, id).join("container.json"), json)?;
    Ok(spec)
}

/// Reconstruit le rootfs d'un conteneur depuis sa provenance :
/// 1. clone d'un autre conteneur dont le rootfs est encore présent ;
/// 2. image locale (les couches sont ré-extraites depuis `<root>/layers/`
///    si le cache `extracted/` a été purgé, sans réseau).
pub fn restore_container_rootfs(
    root: &std::path::Path,
    spec: &ContainerSpec,
) -> Result<(), CoreError> {
    let dest = container_rootfs(root, &spec.id);
    if dest.is_dir() {
        return Ok(());
    }
    if let Some(source) = &spec.source {
        if source.kind == "clone" {
            if let Ok(other) = load_spec(root, &source.reference) {
                let from = container_rootfs(root, &other.id);
                if from.is_dir() {
                    std::fs::create_dir_all(&dest)?;
                    copy_dir_all(&from, &dest)?;
                    return Ok(());
                }
            }
        }
    }
    let image = ImageRef::parse(&spec.image_reference)?;
    let store = crate::store::Store::new(root.to_path_buf());
    let stored = store
        .load_image(&image)?
        .ok_or_else(|| CoreError::Io(format!("image {} absente", spec.image_reference)))?;
    let src = store.ensure_extracted(&stored.meta)?;
    std::fs::create_dir_all(&dest)?;
    copy_dir_all(&src, &dest)?;
    Ok(())
}

pub fn load_spec(root: &std::path::Path, id: &str) -> Result<ContainerSpec, CoreError> {
    let data = std::fs::read(container_dir(root, id).join("container.json"))?;
    Ok(serde_json::from_slice(&data)?)
}

pub fn remove_container_tree(root: &std::path::Path, id: &str) -> Result<(), CoreError> {
    let dir = container_dir(root, id);
    if dir.exists() {
        std::fs::remove_dir_all(&dir)?;
    }
    Ok(())
}

fn copy_dir_all(src: &std::path::Path, dst: &std::path::Path) -> Result<(), CoreError> {
    // (dev, ino) → premier chemin copié : préserve les hardlinks
    // (busybox = ~400 liens vers 1 Mo, sinon ×400 sur le disque).
    let mut links: std::collections::HashMap<(u64, u64), std::path::PathBuf> =
        std::collections::HashMap::new();
    copy_dir_all_inner(src, dst, &mut links)
}
fn copy_dir_all_inner(
    src: &std::path::Path,
    dst: &std::path::Path,
    links: &mut std::collections::HashMap<(u64, u64), std::path::PathBuf>,
) -> Result<(), CoreError> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src).map_err(CoreError::from)? {
        let entry = entry.map_err(CoreError::from)?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        let meta = std::fs::symlink_metadata(&src_path).map_err(CoreError::from)?;
        if meta.file_type().is_symlink() {
            let target = std::fs::read_link(&src_path).map_err(CoreError::from)?;
            #[cfg(unix)]
            std::os::unix::fs::symlink(&target, &dst_path).map_err(CoreError::from)?;
        } else if meta.is_dir() {
            copy_dir_all_inner(&src_path, &dst_path, links)?;
        } else {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let key = (meta.dev(), meta.ino());
                if let Some(first) = links.get(&key) {
                    std::fs::hard_link(first, &dst_path).map_err(CoreError::from)?;
                    continue;
                }
                std::fs::copy(&src_path, &dst_path).map_err(CoreError::from)?;
                // Préserve le bit exécutable (les autres perms sont best-effort en rootless).
                std::fs::set_permissions(&dst_path, meta.permissions()).map_err(CoreError::from)?;
                links.insert(key, dst_path);
            }
            #[cfg(not(unix))]
            {
                std::fs::copy(&src_path, &dst_path).map_err(CoreError::from)?;
            }
        }
    }
    Ok(())
}

/// Statistiques d'une copie de rootfs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CopyStats {
    /// Entrées non copiables (fifo/socket/device) : ignorées.
    pub special: u64,
    /// Entrées illisibles (placeholders udocker en mode 000) : copiées vides.
    pub unreadable: u64,
}

/// Copie un rootfs (migration udocker, clonage d'instance) :
/// hardlinks préservés (repli copie si le FS les refuse), permissions
/// conservées, liens symboliques recréés, placeholders illisibles copiés en
/// fichiers vides de mêmes permissions au lieu d'échouer.
pub fn copy_rootfs(
    src: &std::path::Path,
    dst: &std::path::Path,
    skip_top: &[&str],
) -> Result<CopyStats, CoreError> {
    let mut links: std::collections::HashMap<(u64, u64), std::path::PathBuf> =
        std::collections::HashMap::new();
    let mut stats = CopyStats::default();
    copy_rootfs_inner(src, dst, true, skip_top, &mut links, &mut stats)?;
    Ok(stats)
}

fn copy_rootfs_inner(
    src: &std::path::Path,
    dst: &std::path::Path,
    is_top: bool,
    skip_top: &[&str],
    links: &mut std::collections::HashMap<(u64, u64), std::path::PathBuf>,
    stats: &mut CopyStats,
) -> Result<(), CoreError> {
    std::fs::create_dir_all(dst)?;
    let entries = match std::fs::read_dir(src) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            // Dossier placeholder non listable : on le garde vide.
            stats.unreadable += 1;
            return Ok(());
        }
        Err(e) => return Err(CoreError::Io(format!("lecture {} : {e}", src.display()))),
    };
    for entry in entries {
        let entry = entry.map_err(CoreError::from)?;
        let name = entry.file_name();
        if is_top && skip_top.iter().any(|s| *s == name) {
            continue;
        }
        let src_path = entry.path();
        let dst_path = dst.join(&name);
        let meta = match std::fs::symlink_metadata(&src_path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                stats.unreadable += 1;
                continue;
            }
            Err(e) => return Err(CoreError::Io(format!("stat {} : {e}", src_path.display()))),
        };
        if meta.file_type().is_symlink() {
            let target = match std::fs::read_link(&src_path) {
                Ok(target) => target,
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                    stats.unreadable += 1;
                    continue;
                }
                Err(e) => {
                    return Err(CoreError::Io(format!(
                        "readlink {} : {e}",
                        src_path.display()
                    )))
                }
            };
            #[cfg(unix)]
            std::os::unix::fs::symlink(&target, &dst_path).map_err(CoreError::from)?;
        } else if meta.is_dir() {
            copy_rootfs_inner(&src_path, &dst_path, false, skip_top, links, stats)?;
            // Les permissions des dossiers (ex. /root 0700) doivent survivre.
            std::fs::set_permissions(&dst_path, meta.permissions()).map_err(CoreError::from)?;
        } else if meta.is_file() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let key = (meta.dev(), meta.ino());
                let first = links.get(&key).cloned();
                match first {
                    Some(first) => {
                        // Android refuse les hardlinks : repli copie.
                        if std::fs::hard_link(&first, &dst_path).is_err() {
                            copy_file_or_placeholder(&first, &dst_path, &meta, stats)?;
                        }
                    }
                    None => {
                        let before = stats.unreadable;
                        copy_file_or_placeholder(&src_path, &dst_path, &meta, stats)?;
                        if stats.unreadable == before {
                            links.insert(key, dst_path);
                        }
                    }
                }
            }
            #[cfg(not(unix))]
            {
                std::fs::copy(&src_path, &dst_path).map_err(CoreError::from)?;
            }
        } else {
            // FIFO/socket/device : ne pas ouvrir (un FIFO bloquerait la copie).
            stats.special += 1;
        }
    }
    Ok(())
}

/// Copie un fichier ; un fichier illisible (placeholder udocker vide en mode
/// 000) devient un fichier vide de mêmes permissions.
fn copy_file_or_placeholder(
    src: &std::path::Path,
    dst: &std::path::Path,
    meta: &std::fs::Metadata,
    stats: &mut CopyStats,
) -> Result<(), CoreError> {
    match std::fs::copy(src, dst) {
        Ok(_) => {
            std::fs::set_permissions(dst, meta.permissions()).map_err(CoreError::from)?;
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            std::fs::File::create(dst)
                .map_err(|e| CoreError::Io(format!("placeholder {} : {e}", dst.display())))?;
            std::fs::set_permissions(dst, meta.permissions()).map_err(CoreError::from)?;
            stats.unreadable += 1;
            Ok(())
        }
        Err(e) => Err(CoreError::Io(format!(
            "copie {} → {} : {e}",
            src.display(),
            dst.display()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hardlinks_preserved_not_duplicated() {
        use std::os::unix::fs::MetadataExt;
        let root = std::env::temp_dir().join(format!("rudocker-hltest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let src = root.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("orig"), vec![0u8; 1024]).unwrap();
        std::fs::hard_link(src.join("orig"), src.join("alias")).unwrap();
        let dst = root.join("dst");
        copy_dir_all(&src, &dst).unwrap();
        let a = std::fs::metadata(dst.join("orig")).unwrap();
        let b = std::fs::metadata(dst.join("alias")).unwrap();
        assert_eq!((a.dev(), a.ino()), (b.dev(), b.ino()));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn roundtrip_spec_io() {
        let root = std::env::temp_dir().join(format!("rudocker-ctest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let src = root.join("srcroot");
        std::fs::create_dir_all(src.join("bin")).unwrap();
        std::fs::write(src.join("bin").join("hi"), b"hello").unwrap();
        let img = ImageRef::parse("busybox").unwrap();
        let spec =
            create_container(&root, "abc123", Some("test"), &img, &src, "proot", None).unwrap();
        assert_eq!(spec.id, "abc123");
        let loaded = load_spec(&root, "abc123").unwrap();
        assert_eq!(loaded.name.as_deref(), Some("test"));
        remove_container_tree(&root, "abc123").unwrap();
        assert!(!container_dir(&root, "abc123").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Un conteneur dont le rootfs a été purgé doit être reconstructible
    /// depuis l'image locale (blobs) ou depuis le conteneur source (clone).
    #[test]
    fn restore_rootfs_apres_purge() {
        use sha2::Digest;
        let root = std::env::temp_dir().join(format!("rudocker-restore-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = crate::store::Store::new(root.clone());
        store.ensure_dirs().unwrap();

        // Couche gzip : /data/fichier.
        let mut tar_bytes = Vec::new();
        {
            let enc = flate2::write::GzEncoder::new(&mut tar_bytes, flate2::Compression::default());
            let mut builder = tar::Builder::new(enc);
            let data = b"contenu";
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_path("data/fichier").unwrap();
            header.set_cksum();
            builder
                .append_data(&mut header, "data/fichier", &data[..])
                .unwrap();
            builder.into_inner().unwrap().finish().unwrap();
        }
        let mut hasher = sha2::Sha256::new();
        hasher.update(&tar_bytes);
        let digest = format!("sha256:{}", hex::encode(hasher.finalize()));
        std::fs::write(store.blob_path(&digest), &tar_bytes).unwrap();

        let img = ImageRef::parse("demo/app:latest").unwrap();
        let meta = crate::store::ImageMeta {
            reference: img.to_string(),
            registry: img.registry.clone(),
            repository: img.repository.clone(),
            tag: img.tag.clone(),
            manifest_digest: None,
            config_digest: "sha256:none".into(),
            layers: vec![digest],
            platform_os: "linux".into(),
            platform_arch: "arm64".into(),
        };
        store.save_image(&img, meta.clone()).unwrap();
        let src = store.ensure_extracted(&meta).unwrap();

        // Conteneur créé depuis l'image.
        let spec = create_container(
            &root,
            "c1",
            Some("demo"),
            &img,
            &src,
            "proot",
            Some(ContainerSource {
                kind: "image".into(),
                reference: img.to_string(),
            }),
        )
        .unwrap();
        assert!(container_rootfs(&root, "c1").join("data/fichier").is_file());

        // Purge du rootfs puis restauration.
        std::fs::remove_dir_all(container_rootfs(&root, "c1")).unwrap();
        assert!(!container_rootfs(&root, "c1").exists());
        restore_container_rootfs(&root, &spec).unwrap();
        assert_eq!(
            std::fs::read(container_rootfs(&root, "c1").join("data/fichier")).unwrap(),
            b"contenu"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
