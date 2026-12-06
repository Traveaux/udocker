//! Rotation des logs de service : borne la taille des logs sur un appareil
//! à stockage partagé (téléphone).
//!
//! Sans rotation, un service bavard remplit le disque : le client `earnfm`
//! avait produit 244 Mio de log en 11 jours avant d'être supprimé. Sur un
//! téléphone Android, le stockage est partagé avec les autres applications,
//! donc la place n'est pas extensible.
//!
//! La rotation est de type *copytruncate* : le contenu courant est copié
//! dans `<log>.1` puis le log est tronqué à zéro. Un simple renommage ne
//! conviendrait pas, car le service tourne avec un descripteur ouvert en
//! `O_APPEND` : après un renommage, le processus continuerait d'écrire dans
//! l'ancien fichier jusqu'au prochain démarrage. En `O_APPEND`, la troncature
//! repositionne chaque écriture en fin de fichier, donc le service continue
//! d'écrire dans le log courant sans être redémarré.

use anyhow::{bail, Context, Result};
use std::fs;
use std::path::{Path, PathBuf};

/// Taille maximale d'un log de service avant rotation (10 Mio).
pub const DEFAULT_MAX_BYTES: u64 = 10 * 1024 * 1024;

/// Variable d'environnement permettant de surcharger la limite.
pub const MAX_BYTES_ENV: &str = "RUDOCKER_LOG_MAX_BYTES";

/// Limite de rotation effective, lue dans l'environnement.
///
/// Une valeur invalide est ignorée (on retombe sur le défaut) : une erreur de
/// configuration ne doit pas empêcher le service de démarrer.
pub fn max_bytes_from_env() -> u64 {
    match std::env::var(MAX_BYTES_ENV) {
        Ok(raw) => parse_size(&raw).unwrap_or(DEFAULT_MAX_BYTES),
        Err(_) => DEFAULT_MAX_BYTES,
    }
}

/// Analyse une taille humaine (`512K`, `10M`, `1G`) ou un nombre d'octets.
pub fn parse_size(raw: &str) -> Result<u64> {
    let s = raw.trim();
    if s.is_empty() {
        bail!("taille vide");
    }
    let (num, mult) = match s.as_bytes()[s.len() - 1] {
        b'K' | b'k' => (&s[..s.len() - 1], 1024u64),
        b'M' | b'm' => (&s[..s.len() - 1], 1024 * 1024),
        b'G' | b'g' => (&s[..s.len() - 1], 1024 * 1024 * 1024),
        _ => (s, 1),
    };
    let n: u64 = num
        .trim()
        .parse()
        .with_context(|| format!("taille invalide : '{raw}'"))?;
    n.checked_mul(mult)
        .ok_or_else(|| anyhow::anyhow!("taille hors limites : '{raw}'"))
}

/// Chemin de la génération précédente (`<log>.1`).
fn backup_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".1");
    PathBuf::from(name)
}

/// Rotation *copytruncate* si le log dépasse `max_bytes`.
///
/// Retourne la taille observée avant rotation, ou `None` si le log est
/// absent ou encore sous la limite. La génération précédente est
/// écrasée : une seule génération est conservée, ce qui borne le disque à
/// deux fois la limite par service.
pub fn rotate_if_needed(path: &Path, max_bytes: u64) -> Result<Option<u64>> {
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(e).with_context(|| format!("stat {}", path.display()));
        }
    };
    let size = meta.len();
    if size <= max_bytes {
        return Ok(None);
    }
    let backup = backup_path(path);
    fs::copy(path, &backup).with_context(|| {
        format!(
            "rotation : copie {} vers {}",
            path.display(),
            backup.display()
        )
    })?;
    // Troncature : les écritures suivantes (O_APPEND) repartent au début.
    let file = fs::OpenOptions::new()
        .write(true)
        .open(path)
        .with_context(|| format!("rotation : ouverture {}", path.display()))?;
    file.set_len(0)
        .with_context(|| format!("rotation : troncature {}", path.display()))?;
    Ok(Some(size))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn tmpdir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rudocker-logrotate-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parse_human_sizes() {
        assert_eq!(parse_size("1000").unwrap(), 1000);
        assert_eq!(parse_size("512K").unwrap(), 512 * 1024);
        assert_eq!(parse_size("10m").unwrap(), 10 * 1024 * 1024);
        assert_eq!(parse_size("1G").unwrap(), 1024 * 1024 * 1024);
        assert_eq!(parse_size(" 2M ").unwrap(), 2 * 1024 * 1024);
    }

    #[test]
    fn parse_rejects_invalid() {
        assert!(parse_size("").is_err());
        assert!(parse_size("abc").is_err());
        assert!(parse_size("12X").is_err());
        // Dépassement de capacité : 2^34 Gio * 2^30 Mio ne tient pas en u64.
        assert!(parse_size("17179869184G").is_err());
    }

    #[test]
    fn no_rotation_below_limit() {
        let dir = tmpdir("below");
        let log = dir.join("svc.log");
        fs::write(&log, b"hello").unwrap();
        assert_eq!(rotate_if_needed(&log, 1024).unwrap(), None);
        assert_eq!(fs::read(&log).unwrap(), b"hello");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_log_is_not_an_error() {
        let dir = tmpdir("missing");
        assert_eq!(
            rotate_if_needed(&dir.join("absent.log"), 1024).unwrap(),
            None
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotation_copies_and_truncates() {
        let dir = tmpdir("rotate");
        let log = dir.join("svc.log");
        fs::write(&log, b"0123456789").unwrap();
        let rotated = rotate_if_needed(&log, 4).unwrap();
        assert_eq!(rotated, Some(10));
        // Le contenu est conservé dans la génération précédente.
        assert_eq!(fs::read(backup_path(&log)).unwrap(), b"0123456789");
        // Le log courant est vide.
        assert_eq!(fs::read(&log).unwrap(), b"");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn writes_continue_in_current_log_after_rotation() {
        let dir = tmpdir("append");
        let log = dir.join("svc.log");
        fs::write(&log, b"0123456789").unwrap();
        // Descripteur ouvert en append, comme le superviseur.
        let mut f = fs::OpenOptions::new().append(true).open(&log).unwrap();
        rotate_if_needed(&log, 4).unwrap();
        f.write_all(b"nouveau").unwrap();
        drop(f);
        assert_eq!(fs::read(&log).unwrap(), b"nouveau");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn previous_generation_is_overwritten() {
        let dir = tmpdir("gen");
        let log = dir.join("svc.log");
        fs::write(&log, b"aaaaaaaaaa").unwrap();
        rotate_if_needed(&log, 4).unwrap();
        fs::write(&log, b"bbbbbbbbbb").unwrap();
        rotate_if_needed(&log, 4).unwrap();
        assert_eq!(fs::read(backup_path(&log)).unwrap(), b"bbbbbbbbbb");
        let _ = fs::remove_dir_all(&dir);
    }
}
