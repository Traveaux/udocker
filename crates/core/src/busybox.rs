//! Binaire busybox récupéré à distance selon l'architecture.
//! Aucun binaire embarqué dans rudocker : `setup --install-busybox` télécharge
//! le busybox statique officiel (busybox.net) adapté à l'hôte, puis matérialise
//! un seed rootfs (`<root>/seed/busybox/`) pour `create/run --offline`.
//! Le binaire busybox (GPLv2) n'est donc jamais distribué avec rudocker,
//! il est récupéré au runtime par l'utilisateur (voir assets/README.md).

use crate::errors::CoreError;

const BASE: &str = "https://busybox.net/downloads/binaries";

/// (version, chemin) du busybox statique officiel selon l'arch Rust.
/// Vérifié par HEAD le 2026-10-12 : 200 OK sur les 4 URLs.
pub fn remote_source_for(arch: &str) -> Option<(&'static str, &'static str)> {
    match arch {
        "x86_64" => Some(("1.35.0", "1.35.0-x86_64-linux-musl/busybox")),
        "x86" => Some(("1.35.0", "1.35.0-i686-linux-musl/busybox")),
        "aarch64" => Some(("1.31.0", "1.31.0-defconfig-multiarch-musl/busybox-armv8l")),
        "arm" => Some(("1.31.0", "1.31.0-defconfig-multiarch-musl/busybox-armv7l")),
        _ => None,
    }
}

/// URL effective : surcharge `RUDOCKER_BUSYBOX_URL` ou table par arch.
pub fn remote_url() -> Result<(String, String), CoreError> {
    if let Ok(url) = std::env::var("RUDOCKER_BUSYBOX_URL") {
        if url.is_empty() {
            return Err(CoreError::Io("RUDOCKER_BUSYBOX_URL vide".to_string()));
        }
        return Ok(("surchargée".to_string(), url));
    }
    let arch = std::env::consts::ARCH;
    remote_source_for(arch)
        .map(|(v, p)| (v.to_string(), format!("{BASE}/{p}")))
        .ok_or_else(|| {
            CoreError::Io(format!(
                "arch {arch} non couverte (x86_64/x86/aarch64/arm) — utilisez RUDOCKER_BUSYBOX_URL"
            ))
        })
}

pub fn installed_path(root: &std::path::Path) -> std::path::PathBuf {
    root.join("bin").join("busybox")
}

pub fn seed_root(root: &std::path::Path) -> std::path::PathBuf {
    root.join("seed").join("busybox")
}

/// Vérifie un binaire téléchargé (taille + magic ELF), le supprime si invalide.
pub fn verify_downloaded(path: &std::path::Path) -> Result<(), CoreError> {
    let data = std::fs::read(path)?;
    let ok = data.len() > 500_000 && data.get(..4) == Some(&[0x7f, b'E', b'L', b'F'][..]);
    if !ok {
        let _ = std::fs::remove_file(path);
        return Err(CoreError::Io(format!(
            "busybox téléchargé invalide ({} octets, ELF attendu)",
            data.len()
        )));
    }
    Ok(())
}

/// Télécharge le busybox adapté à l'hôte vers `<root>/bin/busybox` (chmod 755).
pub async fn install_bin(root: &std::path::Path) -> Result<std::path::PathBuf, CoreError> {
    let (version, url) = remote_url()?;
    tracing::info!(
        "téléchargement busybox {version} pour {}",
        std::env::consts::ARCH
    );
    let dest = installed_path(root);
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let client = crate::net::client_builder()
        .user_agent("rudocker/0.1.0 setup-busybox")
        .build()
        .map_err(CoreError::from)?;
    let bytes = client
        .get(&url)
        .send()
        .await?
        .error_for_status()
        .map_err(|e| CoreError::Http(format!("busybox {url} : {e}")))?
        .bytes()
        .await?;
    std::fs::write(&dest, &bytes)?;
    if let Err(e) = verify_downloaded(&dest) {
        return Err(CoreError::Io(format!("{url} : {e}")));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&dest)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&dest, perms)?;
    }
    Ok(dest)
}

/// Liste les applets via `<bin>/busybox --list` (le binaire statique tourne partout).
pub fn list_applets(busybox_bin: &std::path::Path) -> Result<Vec<String>, CoreError> {
    let out = std::process::Command::new(busybox_bin)
        .arg("--list")
        .output()
        .map_err(|e| CoreError::Io(format!("busybox --list : {e}")))?;
    if !out.status.success() {
        return Err(CoreError::Io("busybox --list : exit non nul".to_string()));
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect())
}

/// Matérialise le seed rootfs : `<seed>/bin/busybox` + un symlink par applet
/// + dossiers de base. Exige le binaire installé (`setup --install-busybox`).
///
/// Idempotent, 100% local (aucun réseau).
pub fn materialize_seed(root: &std::path::Path) -> Result<std::path::PathBuf, CoreError> {
    let bin_path = installed_path(root);
    if !bin_path.is_file() {
        return Err(CoreError::Io(
            "busybox non installé : `rudocker setup --install-busybox` d'abord".to_string(),
        ));
    }
    let seed = seed_root(root);
    let bin_dir = seed.join("bin");
    std::fs::create_dir_all(&bin_dir)?;
    for d in ["etc", "tmp", "proc", "sys", "dev", "root", "home"] {
        std::fs::create_dir_all(seed.join(d))?;
    }
    let seed_bin = bin_dir.join("busybox");
    if !seed_bin.is_file() {
        std::fs::copy(&bin_path, &seed_bin)?;
    }
    let applets = list_applets(&bin_path)?;
    if applets.is_empty() {
        return Err(CoreError::Io("aucune applet busybox listée".to_string()));
    }
    for applet in &applets {
        if applet.contains('/') || applet == "." || applet == ".." || applet.is_empty() {
            continue;
        }
        let link = bin_dir.join(applet);
        if link.exists() || link.is_symlink() {
            continue;
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink("busybox", &link).map_err(CoreError::from)?;
    }
    let sh = bin_dir.join("sh");
    if !sh.exists() && !sh.is_symlink() {
        #[cfg(unix)]
        std::os::unix::fs::symlink("busybox", &sh).map_err(CoreError::from)?;
    }
    Ok(seed)
}

/// Statut busybox pour `doctor`.
#[derive(Debug, Clone)]
pub struct BusyboxStatus {
    /// Version distante prévue pour cet hôte (None si arch non couverte).
    pub remote_version: Option<String>,
    pub installed: bool,
    pub installed_path: Option<String>,
    pub seed_ready: bool,
}

pub fn status(root: &std::path::Path) -> BusyboxStatus {
    let installed = installed_path(root);
    let seed_bin = seed_root(root).join("bin").join("busybox");
    BusyboxStatus {
        remote_version: remote_source_for(std::env::consts::ARCH).map(|(v, _)| v.to_string()),
        installed: installed.is_file(),
        installed_path: installed
            .is_file()
            .then(|| installed.to_string_lossy().to_string()),
        seed_ready: seed_bin.is_file(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_couvre_x86_64() {
        let (v, p) = remote_source_for("x86_64").expect("x86_64 couvert");
        assert_eq!(v, "1.35.0");
        assert!(p.ends_with("busybox"));
        assert!(remote_source_for("mips").is_none());
    }

    #[test]
    fn verify_rejette_non_elf() {
        let dir = std::env::temp_dir().join(format!("rudocker-bbneg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("bad");
        std::fs::write(&f, b"pas un elf").unwrap();
        assert!(verify_downloaded(&f).is_err());
        assert!(!f.exists()); // supprimé
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn materialize_avec_faux_binaire() {
        // Faux busybox : script qui répond à --list (aucun réseau, aucun vrai binaire).
        let root = std::env::temp_dir().join(format!("rudocker-bbtest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let bin_dir = root.join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let fake = bin_dir.join("busybox");
        std::fs::write(&fake, "#!/bin/sh\nprintf 'sh\\necho\\ncat\\n'\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut p = std::fs::metadata(&fake).unwrap().permissions();
            p.set_mode(0o755);
            std::fs::set_permissions(&fake, p).unwrap();
        }
        let seed = materialize_seed(&root).unwrap();
        assert!(seed.join("bin").join("busybox").is_file());
        assert!(seed.join("bin").join("sh").is_symlink());
        assert!(seed.join("bin").join("echo").is_symlink());
        // Idempotent.
        materialize_seed(&root).unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }
}
