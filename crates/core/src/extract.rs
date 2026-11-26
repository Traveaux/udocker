//! Extraction des layers gzip/zstd+tar avec whiteouts OCI.
//! Règles (compat udocker _apply_whiteouts) :
//! - fichier `.wh.<nom>` → supprime `<nom>` (fichier ou arbre) puis supprime le marqueur.
//! - fichier `.wh..wh..opq` dans un dir → rend ce dir opaque (vide le dir des contenus
//!   des layers précédents, avant d'appliquer le contenu du layer courant).
//! - préserve perms/liens via la crate tar (pax). Pas de chown root (rootless).

use crate::errors::CoreError;
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};

/// Magic gzip (RFC 1952).
const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];
/// Magic d'une frame zstd (RFC 8878).
const ZSTD_MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WhiteoutAction {
    Remove(PathBuf),
    OpaqueDir(PathBuf),
}

/// Extrait un blob gzip (layer) dans `dest` (crée si besoin).
pub fn extract_gzip_layer(blob: &Path, dest: &Path) -> Result<(), CoreError> {
    std::fs::create_dir_all(dest)?;
    let file = std::fs::File::open(blob)?;
    let gz = flate2::read::GzDecoder::new(file);
    extract_tar_stream(gz, dest)
}

/// Extrait un layer gzip, zstd ou tar brut (format udocker v1 local).
///
/// Le format est déduit du contenu (magic), pas du mediaType du manifeste :
/// `LayerInfo` ne le conserve pas et les registres servent indifféremment
/// `application/vnd.oci.image.layer.v1.tar+gzip` et `…tar+zstd`.
pub fn extract_layer(blob: &Path, dest: &Path) -> Result<(), CoreError> {
    use std::io::{BufReader, Seek, SeekFrom};
    std::fs::create_dir_all(dest)?;
    let mut file = std::fs::File::open(blob)?;
    let mut magic = [0u8; 4];
    let n = file.read(&mut magic)?;
    file.seek(SeekFrom::Start(0))?;
    let reader = BufReader::new(file);
    if n >= 2 && magic[..2] == GZIP_MAGIC {
        let gz = flate2::read::GzDecoder::new(reader);
        extract_tar_stream(gz, dest)
    } else if n >= 4 && magic == ZSTD_MAGIC {
        let zstd = ruzstd::decoding::StreamingDecoder::new(reader)
            .map_err(|e| CoreError::Io(format!("zstd {} : {e}", blob.display())))?;
        extract_tar_stream(zstd, dest)
    } else {
        extract_tar_stream(reader, dest)
    }
}

/// Rend `rel` et ses ancêtres inscriptibles pendant l'extraction.
///
/// Les images positionnent souvent des répertoires en `0555` ; sous un uid
/// non-root, les entrées suivantes (ou la couche suivante) ne peuvent plus y
/// écrire. On mémorise le mode à restaurer : pour un répertoire déjà présent,
/// son mode courant ; pour un répertoire du tar, le mode voulu de l'en-tête.
fn make_dirs_writable(dest: &Path, rel: &Path, modes: &mut HashMap<PathBuf, std::fs::Permissions>) {
    use std::os::unix::fs::PermissionsExt;
    let mut cur = PathBuf::new();
    for comp in rel.components() {
        cur.push(comp);
        let path = dest.join(&cur);
        if let Ok(md) = std::fs::metadata(&path) {
            if md.is_dir() {
                let perm = md.permissions();
                modes.entry(cur.clone()).or_insert_with(|| perm.clone());
                let mut tmp = perm;
                tmp.set_mode(tmp.mode() | 0o700);
                let _ = std::fs::set_permissions(&path, tmp);
            }
        }
    }
}

/// Restaure les modes mémorisés une fois l'extraction et les whiteouts finis.
fn restore_dir_modes(
    dest: &Path,
    modes: HashMap<PathBuf, std::fs::Permissions>,
) -> Result<(), CoreError> {
    for (rel, perm) in modes {
        let path = dest.join(rel);
        if path.is_dir() {
            std::fs::set_permissions(path, perm)?;
        }
    }
    Ok(())
}

/// Extrait un flux tar (déjà décompressé) + applique les whiteouts au fil de l'eau.
/// Stratégie simple et sûre : extrait tout, puis balaye les marqueurs.
fn extract_tar_stream<R: Read>(stream: R, dest: &Path) -> Result<(), CoreError> {
    let mut archive = tar::Archive::new(stream);
    let mut dir_modes: HashMap<PathBuf, std::fs::Permissions> = HashMap::new();
    // unpack preserve_permissions par défaut ; on refuse les chemins absolus / .. .
    for entry in archive
        .entries()
        .map_err(|e| CoreError::Io(e.to_string()))?
    {
        let mut entry = entry.map_err(|e| CoreError::Io(e.to_string()))?;
        let path: PathBuf = entry
            .path()
            .map_err(|e| CoreError::Io(e.to_string()))?
            .into_owned();
        if path.is_absolute()
            || path
                .components()
                .any(|c| c == std::path::Component::ParentDir)
        {
            continue; // ignore chemins dangereux
        }
        // Rend les parents (et le répertoire lui-même) accessibles en écriture
        // avant l'unpack, qui applique ensuite le mode de l'en-tête.
        make_dirs_writable(dest, &path, &mut dir_modes);
        let is_dir = entry.header().entry_type().is_dir();
        if is_dir {
            use std::os::unix::fs::PermissionsExt;
            let wanted = std::fs::Permissions::from_mode(
                entry
                    .header()
                    .mode()
                    .map_err(|e| CoreError::Io(e.to_string()))?,
            );
            dir_modes.insert(path.clone(), wanted);
        }
        // Android interdit les hardlinks dans les données d'application
        // (SELinux) : tar échoue sur les applets busybox. Repli copie.
        if entry.header().entry_type() == tar::EntryType::Link {
            if let Some(target) = entry
                .link_name()
                .map_err(|e| CoreError::Io(e.to_string()))?
            {
                let target = target.into_owned();
                if target.is_absolute()
                    || target
                        .components()
                        .any(|c| c == std::path::Component::ParentDir)
                {
                    continue;
                }
                let src = dest.join(&target);
                let out = dest.join(&path);
                if let Some(parent) = out.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                if std::fs::hard_link(&src, &out).is_ok() {
                    continue;
                }
                std::fs::copy(&src, &out)?;
                if let Ok(md) = std::fs::metadata(&src) {
                    std::fs::set_permissions(&out, md.permissions())?;
                }
                continue;
            }
        }
        entry
            .unpack_in(dest)
            .map_err(|e| CoreError::Io(format!("{} : {e}", path.display())))?;
        if is_dir {
            make_dirs_writable(dest, &path, &mut dir_modes);
        }
    }
    apply_whiteouts(dest)?;
    restore_dir_modes(dest, dir_modes)
}

/// Balaye `root` pour appliquer `.wh.*` et `.wh..wh..opq`.
pub fn apply_whiteouts(root: &Path) -> Result<(), CoreError> {
    // Collecte d'abord (évite mutation pendant visite).
    let mut removes: Vec<PathBuf> = Vec::new();
    let mut opaques: Vec<PathBuf> = Vec::new();
    collect_whiteouts(root, root, &mut removes, &mut opaques)?;
    // Opaques : vider le dir (sauf le marqueur lui-même qui sera supprimé).
    for dir in &opaques {
        if dir.is_dir() {
            for entry in std::fs::read_dir(dir).map_err(CoreError::from)? {
                let entry = entry.map_err(CoreError::from)?;
                let p = entry.path();
                if p.file_name().and_then(|n| n.to_str()) == Some(".wh..wh..opq") {
                    continue;
                }
                remove_path(&p)?;
            }
        }
    }
    // Removes ciblés.
    for target in &removes {
        if target.exists() || target.is_symlink() {
            remove_path(target)?;
        }
    }
    // Supprime tous les marqueurs restants.
    remove_markers(root)?;
    Ok(())
}

fn collect_whiteouts(
    root: &Path,
    dir: &Path,
    removes: &mut Vec<PathBuf>,
    opaques: &mut Vec<PathBuf>,
) -> Result<(), CoreError> {
    // Évite de suivre les symlinks comme dirs.
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return Ok(()),
    };
    // Snapshot des noms pour stabilité.
    let mut names: Vec<PathBuf> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(CoreError::from)?;
        names.push(entry.path());
    }
    // D'abord les marqueurs du niveau courant.
    let mut subdirs: Vec<PathBuf> = Vec::new();
    for path in names {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        if name == ".wh..wh..opq" {
            if let Some(parent) = path.parent() {
                opaques.push(parent.to_path_buf());
            }
            continue;
        }
        if let Some(stripped) = name.strip_prefix(".wh.") {
            if let Some(parent) = path.parent() {
                removes.push(parent.join(stripped));
            }
            continue;
        }
        // Descente (pas dans les symlinks).
        if path.is_dir() && !path.is_symlink() {
            // Si opaque, les enfants des layers précédents seront vidés ;
            // on descend quand même pour les marqueurs imbriqués.
            let _ = root;
            subdirs.push(path);
        }
    }
    for sub in subdirs {
        // Si ce subdir est lui-même opaque, vider d'abord ses anciens contenus
        // n'est fait qu'au niveau parent ; ici on continue la collecte.
        collect_whiteouts(root, &sub, removes, opaques)?;
    }
    Ok(())
}

fn remove_markers(dir: &Path) -> Result<(), CoreError> {
    let mut subdirs = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return Ok(()),
    };
    for entry in entries {
        let entry = entry.map_err(CoreError::from)?;
        let path = entry.path();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name == ".wh..wh..opq" || name.starts_with(".wh.") {
            remove_path(&path)?;
            continue;
        }
        if path.is_dir() && !path.is_symlink() {
            subdirs.push(path);
        }
    }
    for sub in subdirs {
        remove_markers(&sub)?;
    }
    Ok(())
}

fn remove_path(p: &Path) -> Result<(), CoreError> {
    // Utilise symlink_metadata pour ne pas suivre les liens.
    let meta = match std::fs::symlink_metadata(p) {
        Ok(m) => m,
        Err(_) => return Ok(()),
    };
    if meta.is_dir() && !meta.file_type().is_symlink() {
        std::fs::remove_dir_all(p)?;
    } else {
        let _ = std::fs::remove_file(p);
    }
    Ok(())
}

/// Liste les whiteouts SANS les appliquer (utile pour tests / debug).
pub fn scan_whiteouts(root: &Path) -> Result<(Vec<PathBuf>, HashSet<PathBuf>), CoreError> {
    let mut removes = Vec::new();
    let mut opaques = Vec::new();
    collect_whiteouts(root, root, &mut removes, &mut opaques)?;
    Ok((removes, opaques.into_iter().collect()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opaque_and_remove_markers_detected() {
        let dir = std::env::temp_dir().join(format!("rudocker-wotest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("a")).unwrap();
        std::fs::write(dir.join("a").join("keep"), b"x").unwrap();
        std::fs::write(dir.join("a").join(".wh..wh..opq"), b"").unwrap();
        std::fs::write(dir.join(".wh.gone"), b"").unwrap();
        std::fs::write(dir.join("gone"), b"y").unwrap();
        apply_whiteouts(&dir).unwrap();
        assert!(!dir.join("gone").exists());
        assert!(!dir.join(".wh.gone").exists());
        assert!(!dir.join("a").join(".wh..wh..opq").exists());
        // opaque a vidé a/keep
        assert!(!dir.join("a").join("keep").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hardlink_entry_extracted_as_copy_or_link() {
        let dir = std::env::temp_dir().join(format!("rudocker-hltest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let blob = dir.join("layer.tar");
        {
            let mut builder = tar::Builder::new(std::fs::File::create(&blob).unwrap());
            let mut h = tar::Header::new_gnu();
            h.set_size(3);
            h.set_mode(0o755);
            h.set_cksum();
            builder
                .append_data(&mut h, "bin/tool", &b"abc"[..])
                .unwrap();
            let mut link = tar::Header::new_gnu();
            link.set_entry_type(tar::EntryType::Link);
            link.set_size(0);
            link.set_mode(0o755);
            link.set_link_name("bin/tool").unwrap();
            link.set_cksum();
            builder
                .append_data(&mut link, "bin/tool2", &[][..])
                .unwrap();
            builder.finish().unwrap();
        }
        let out = dir.join("out");
        extract_layer(&blob, &out).unwrap();
        assert_eq!(std::fs::read(out.join("bin/tool2")).unwrap(), b"abc");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn readonly_dir_is_writable_during_extraction() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("rudocker-rodir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut tar_bytes: Vec<u8> = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            let mut d = tar::Header::new_gnu();
            d.set_entry_type(tar::EntryType::Directory);
            d.set_size(0);
            d.set_mode(0o555);
            d.set_cksum();
            builder.append_data(&mut d, "app/venv/", &[][..]).unwrap();
            let mut f = tar::Header::new_gnu();
            f.set_size(4);
            f.set_mode(0o644);
            f.set_cksum();
            builder
                .append_data(&mut f, "app/venv/tool", &b"test"[..])
                .unwrap();
            builder.finish().unwrap();
        }
        let blob = dir.join("layer.tar");
        std::fs::write(&blob, tar_bytes).unwrap();
        let out = dir.join("out");
        extract_layer(&blob, &out).unwrap();
        assert_eq!(std::fs::read(out.join("app/venv/tool")).unwrap(), b"test");
        assert_eq!(
            std::fs::metadata(out.join("app/venv"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o555
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn zstd_layer_extracted() {
        use ruzstd::encoding::{compress_to_vec, CompressionLevel};
        let dir = std::env::temp_dir().join(format!("rudocker-zstdtest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut tar_bytes: Vec<u8> = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            let mut h = tar::Header::new_gnu();
            h.set_size(5);
            h.set_mode(0o644);
            h.set_cksum();
            builder
                .append_data(&mut h, "etc/hello", &b"salut"[..])
                .unwrap();
            builder.finish().unwrap();
        }
        let blob = dir.join("layer.tar.zst");
        std::fs::write(
            &blob,
            compress_to_vec(&tar_bytes[..], CompressionLevel::Fastest),
        )
        .unwrap();
        let out = dir.join("out");
        extract_layer(&blob, &out).unwrap();
        assert_eq!(std::fs::read(out.join("etc/hello")).unwrap(), b"salut");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
