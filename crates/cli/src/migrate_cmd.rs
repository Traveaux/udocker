//! `rudocker migrate` : importe un dépôt udocker 1.3.17 (ex. Termux) dans rudocker.
//! Lit `~/.udocker` (jamais modifié) : repos (TAG/manifest/layers), conteneurs
//! (ROOT, noms via symlinks, imagerepo.name), binaire proot réutilisé.
//! Écrit dans la racine rudocker : images (meta+config+extracted), conteneurs
//! (copie ROOT, hardlinks intra-arbre préservés), SQLite, `<root>/bin/proot`.
//!
//! Hypothèses vérifiées (Termux udocker 1.3.17) : marqueur `v2`, blobs nommés
//! `sha256:<hex>` dans le dossier du tag, manifest = manifeste simple OU liste
//! (sélection arch hôte), couches gzip (+erreur claire sinon).

use anyhow::{Context, Result};
use rudocker_core::ImageRef;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::{build_cmd::index_image, emit_json};

pub(crate) struct MigrateReport {
    pub images: Vec<String>,
    pub containers: Vec<(String, Option<String>)>,
    pub proot: Option<String>,
    pub warnings: Vec<String>,
}

/// Point d'entrée CLI.
pub(crate) async fn cmd_migrate(
    udocker_dir: Option<&Path>,
    root: &Path,
    dry_run: bool,
    as_json: bool,
) -> Result<()> {
    let udir = udocker_dir
        .map(Path::to_path_buf)
        .or_else(dirs::home_dir)
        .map(|h| h.join(".udocker"))
        .ok_or_else(|| anyhow::anyhow!("dossier udocker introuvable"))?;
    // udocker_dir explicite prioritaire.
    let udir = udocker_dir.map(Path::to_path_buf).unwrap_or(udir);
    if !udir.join("repos").is_dir() {
        anyhow::bail!("pas un dépôt udocker : {}", udir.display());
    }
    let mut rep = MigrateReport {
        images: Vec::new(),
        containers: Vec::new(),
        proot: None,
        warnings: Vec::new(),
    };
    // 1. Images. Une image illisible (format v1 exotique, blob manquant) ne doit
    // pas bloquer la migration des autres images ni des conteneurs.
    for img in discover_images(&udir)? {
        if let Err(e) = migrate_image(root, &udir, &img, dry_run, &mut rep) {
            rep.warnings
                .push(format!("image {} ignorée : {e:#}", img.reference));
        }
    }
    // 2. Conteneurs (dirs réels ; symlinks = noms).
    for cont in discover_containers(&udir)? {
        if let Err(e) = migrate_container(root, &udir, &cont, dry_run, &mut rep) {
            rep.warnings
                .push(format!("conteneur {} ignoré : {e:#}", cont.id));
        }
    }
    // 3. proot existant (ex. proot-arm64) → <root>/bin/proot.
    if let Some(src) = find_udocker_proot(&udir) {
        if !dry_run {
            let dest = root.join("bin").join("proot");
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::copy(&src, &dest)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mut p = std::fs::metadata(&dest)?.permissions();
                p.set_mode(0o755);
                std::fs::set_permissions(&dest, p)?;
            }
        }
        rep.proot = Some(src.to_string_lossy().to_string());
    } else {
        rep.warnings.push(
            "aucun binaire proot trouvé dans le dépôt udocker : `rudocker setup --install-proot`"
                .to_string(),
        );
    }
    if as_json {
        emit_json(&serde_json::json!({
            "images": rep.images,
            "containers": rep.containers.iter().map(|(id, name)| serde_json::json!({"id": id, "name": name})).collect::<Vec<_>>(),
            "proot": rep.proot,
            "warnings": rep.warnings,
            "dry_run": dry_run,
        }));
    } else {
        if dry_run {
            println!("(dry-run : aucune écriture)");
        }
        println!("images migrées : {}", rep.images.len());
        for i in &rep.images {
            println!("  {i}");
        }
        println!("conteneurs migrés : {}", rep.containers.len());
        for (id, name) in &rep.containers {
            println!("  {id} {}", name.clone().unwrap_or_default());
        }
        if let Some(p) = &rep.proot {
            println!("proot réutilisé : {p}");
        }
        for w in &rep.warnings {
            eprintln!("avertissement: {w}");
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- images

struct UdockerImage {
    reference: ImageRef,
    tag_dir: PathBuf,
}

fn discover_images(udir: &Path) -> Result<Vec<UdockerImage>> {
    let mut out = Vec::new();
    let repos = udir.join("repos");
    let mut tag_dirs = Vec::new();
    collect_tag_dirs(&repos, &repos, &mut tag_dirs)?;
    tag_dirs.sort();
    for dir in tag_dirs {
        let rel = dir.strip_prefix(&repos).unwrap_or(&dir);
        // repo_path = parent, tag = nom du dossier (ou contenu TAG "repo:tag").
        let tag_name = dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("latest")
            .to_string();
        let repo_path = rel
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        let ref_str = if tag_name.contains(':') {
            tag_name.clone()
        } else if repo_path.is_empty() {
            format!("{tag_name}:latest")
        } else {
            format!("{repo_path}:{tag_name}")
        };
        // Le TAG udocker contient souvent un chemin absolu
        // (`~/.udocker/repos/org/img:tag`) : on ne l'utilise que s'il est
        // relatif et plausible. Le chemin relatif sous repos/ fait foi.
        let tag_file = std::fs::read_to_string(dir.join("TAG"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| {
                !s.starts_with('/')
                    && !s.contains('\\')
                    && s.rsplit_once(':')
                        .map(|(_, t)| !t.is_empty() && !t.contains('/'))
                        .unwrap_or(false)
            });
        let ref_str = tag_file.unwrap_or(ref_str);
        match ImageRef::parse(&ref_str) {
            Ok(reference) => out.push(UdockerImage {
                reference,
                tag_dir: dir,
            }),
            Err(e) => eprintln!("avertissement: référence ignorée '{ref_str}' : {e}"),
        }
    }
    Ok(out)
}

fn collect_tag_dirs(base: &Path, dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    let entries = std::fs::read_dir(dir).with_context(|| format!("lecture {}", dir.display()))?;
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if !path.is_dir() && !path.is_symlink() {
            continue;
        }
        // Un dossier de tag contient TAG ou manifest (+ v1/v2).
        if path.join("TAG").exists() || path.join("manifest").exists() {
            out.push(path);
        } else if path != *base {
            // Descente bornée (repos/a/b:tag → 2 niveaux max sous repos/).
            let depth = path
                .strip_prefix(base)
                .map(|p| p.components().count())
                .unwrap_or(9);
            if depth < 3 {
                collect_tag_dirs(base, &path, out)?;
            }
        }
    }
    Ok(())
}

/// Cherche un blob par digest : dossier du tag puis layers/ (plusieurs nommages).
fn find_blob(udir: &Path, tag_dir: &Path, digest: &str) -> Option<PathBuf> {
    let hex = digest.strip_prefix("sha256:").unwrap_or(digest);
    let candidates = [
        tag_dir.join(digest),
        tag_dir.join(format!("sha256_{hex}")),
        udir.join("layers").join(format!("sha256_{hex}.layer")),
        udir.join("layers").join(format!("{hex}.layer")),
        udir.join("layers").join(digest),
    ];
    candidates.into_iter().find(|p| p.is_file())
}

fn is_gzip(path: &Path) -> bool {
    std::fs::File::open(path)
        .and_then(|mut f| {
            use std::io::Read;
            let mut magic = [0u8; 2];
            f.read_exact(&mut magic)?;
            Ok(magic == [0x1f, 0x8b])
        })
        .unwrap_or(false)
}

fn migrate_image(
    root: &Path,
    udir: &Path,
    img: &UdockerImage,
    dry_run: bool,
    rep: &mut MigrateReport,
) -> Result<()> {
    let store = rudocker_core::store::Store::new(root.to_path_buf());
    if !dry_run {
        store.ensure_dirs()?;
    }
    if store.load_image(&img.reference)?.is_some() {
        rep.warnings
            .push(format!("image {} déjà présente, ignorée", img.reference));
        return Ok(());
    }
    if img.tag_dir.join("manifest").is_file() {
        migrate_image_v2(root, udir, img, dry_run, rep, &store)
    } else if img.tag_dir.join("ancestry").is_file() && img.tag_dir.join("container.json").is_file()
    {
        migrate_image_v1(root, udir, img, dry_run, rep, &store)
    } else {
        anyhow::bail!(
            "ni manifest v2 ni format v1 (ancestry+container.json) dans {}",
            img.tag_dir.display()
        )
    }
}

/// Image v2 (manifest simple ou liste) : couches gzip.
fn migrate_image_v2(
    root: &Path,
    udir: &Path,
    img: &UdockerImage,
    dry_run: bool,
    rep: &mut MigrateReport,
    store: &rudocker_core::store::Store,
) -> Result<()> {
    // Manifest local : simple (layers[]) ou liste (manifests[] → arch hôte).
    let manifest_raw = std::fs::read(img.tag_dir.join("manifest"))
        .with_context(|| format!("manifest absent pour {} (corrompu ?)", img.reference))?;
    let manifest: serde_json::Value = serde_json::from_slice(&manifest_raw)
        .with_context(|| format!("manifest illisible pour {}", img.reference))?;
    let single = if manifest.get("layers").is_some() {
        manifest.clone()
    } else if let Some(list) = manifest.get("manifests").and_then(|m| m.as_array()) {
        let want = host_arch();
        let entry = list
            .iter()
            .find(|m| {
                m.get("platform")
                    .and_then(|p| p.get("architecture"))
                    .and_then(|a| a.as_str())
                    .map(|a| a == want)
                    .unwrap_or(false)
            })
            .or_else(|| list.first())
            .ok_or_else(|| anyhow::anyhow!("liste de manifests vide"))?;
        let digest = entry
            .get("digest")
            .and_then(|d| d.as_str())
            .ok_or_else(|| anyhow::anyhow!("entrée manifest sans digest"))?;
        let child_path = find_blob(udir, &img.tag_dir, digest).ok_or_else(|| {
            anyhow::anyhow!("manifeste {digest} introuvable localement (re-pull requis ?)")
        })?;
        let child_raw = std::fs::read(&child_path)?;
        serde_json::from_slice(&child_raw).with_context(|| "manifeste enfant illisible")?
    } else {
        anyhow::bail!("manifest ni simple ni liste pour {}", img.reference);
    };
    let layers: Vec<String> = single
        .get("layers")
        .and_then(|l| l.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|e| e.get("digest").and_then(|d| d.as_str()).map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    if layers.is_empty() {
        anyhow::bail!("aucune couche listée pour {}", img.reference);
    }
    let config_digest = single
        .pointer("/config/digest")
        .and_then(|d| d.as_str())
        .map(str::to_string);
    // Plateforme : config si dispo, sinon hôte (binaire tournant = natif, cf. pas de qemu).
    let mut platform_os = "linux".to_string();
    let mut platform_arch = host_arch().to_string();
    let mut config_json: Option<Vec<u8>> = None;
    if let Some(cd) = &config_digest {
        if let Some(p) = find_blob(udir, &img.tag_dir, cd) {
            if let Ok(bytes) = std::fs::read(&p) {
                if let Ok(cfg) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                    if let Some(a) = cfg.get("architecture").and_then(|a| a.as_str()) {
                        platform_arch = a.to_string();
                    }
                    if let Some(o) = cfg.get("os").and_then(|o| o.as_str()) {
                        platform_os = o.to_string();
                    }
                }
                config_json = Some(bytes);
            }
        }
    }
    if dry_run {
        rep.images.push(img.reference.to_string());
        return Ok(());
    }
    // Blobs → store (vérif sha256, copie).
    let mut ordered_digests = Vec::with_capacity(layers.len());
    for digest in &layers {
        let src = find_blob(udir, &img.tag_dir, digest)
            .ok_or_else(|| anyhow::anyhow!("couche {digest} introuvable pour {}", img.reference))?;
        if !is_gzip(&src) {
            anyhow::bail!(
                "couche {digest} non-gzip (zstd ? non supporté, signalez-le) pour {}",
                img.reference
            );
        }
        let dest = store.blob_path(digest);
        if !dest.exists() {
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::copy(&src, &dest)?;
        }
        verify_sha256(&dest, digest)?;
        ordered_digests.push(digest.clone());
    }
    // Config → store (recopiée pour Env/Cmd/futurs runs).
    if let Some(bytes) = config_json {
        let _ = store.save_config_json(&img.reference, &bytes);
    } else {
        rep.warnings.push(format!(
            "config absente pour {} (défauts ENV/Cmd)",
            img.reference
        ));
    }
    let config_blob_digest = config_digest.unwrap_or_else(|| "sha256:missing".to_string());
    let meta = rudocker_core::store::ImageMeta {
        reference: img.reference.to_string(),
        registry: img.reference.registry.clone(),
        repository: img.reference.repository.clone(),
        tag: img.reference.tag.clone(),
        manifest_digest: None,
        config_digest: config_blob_digest,
        layers: ordered_digests,
        platform_os,
        platform_arch,
    };
    store.save_image(&img.reference, meta.clone())?;
    index_image(root, &meta);
    // Extracted : rejoue les couches dans l'ordre (whiteouts gérés).
    let dest = rudocker_core::container::extracted_dir(
        root,
        &img.reference,
        &meta.platform_os,
        &meta.platform_arch,
    );
    if dest.exists() {
        std::fs::remove_dir_all(&dest)?;
    }
    std::fs::create_dir_all(&dest)?;
    for digest in &meta.layers {
        rudocker_core::extract_gzip_layer(&store.blob_path(digest), &dest)?;
    }
    rep.images.push(img.reference.to_string());
    Ok(())
}

/// Image v1 locale (udocker build / import) : `ancestry` + `container.json`,
/// couches tar non compressées nommées `<layer_id>.layer`. Les identifiants
/// d'ancestry sont appliqués dans l'ordre inverse (base → sommet) et le
/// digest réel est le sha256 du fichier `.layer` (diff_id OCI).
fn migrate_image_v1(
    root: &Path,
    udir: &Path,
    img: &UdockerImage,
    dry_run: bool,
    rep: &mut MigrateReport,
    store: &rudocker_core::store::Store,
) -> Result<()> {
    let ancestry_raw = std::fs::read(img.tag_dir.join("ancestry"))
        .with_context(|| format!("ancestry absent pour {}", img.reference))?;
    let ancestry: Vec<String> = serde_json::from_slice(&ancestry_raw)
        .with_context(|| format!("ancestry illisible pour {}", img.reference))?;
    if ancestry.is_empty() {
        anyhow::bail!("ancestry vide pour {}", img.reference);
    }
    for id in &ancestry {
        if id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            anyhow::bail!("identifiant de couche v1 invalide : {id}");
        }
    }
    let cfg_bytes = std::fs::read(img.tag_dir.join("container.json"))
        .with_context(|| format!("container.json absent pour {}", img.reference))?;
    let cfg: serde_json::Value = serde_json::from_slice(&cfg_bytes)
        .with_context(|| format!("container.json illisible pour {}", img.reference))?;
    if dry_run {
        rep.images.push(img.reference.to_string());
        return Ok(());
    }
    let mut layers = Vec::with_capacity(ancestry.len());
    for layer_id in ancestry.iter().rev() {
        let src = find_v1_layer(udir, &img.tag_dir, layer_id).ok_or_else(|| {
            anyhow::anyhow!(
                "couche v1 {layer_id}.layer introuvable pour {}",
                img.reference
            )
        })?;
        let hex_digest = sha256_file(&src)?;
        let digest = format!("sha256:{hex_digest}");
        let dest = store.blob_path(&digest);
        if !dest.exists() {
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::copy(&src, &dest)?;
        }
        verify_sha256(&dest, &digest)?;
        layers.push(digest);
    }
    let config_digest = format!("sha256:{}", sha256_bytes(&cfg_bytes));
    store.save_config_json(&img.reference, &cfg_bytes)?;
    let platform_os = cfg
        .get("os")
        .and_then(|v| v.as_str())
        .unwrap_or("linux")
        .to_string();
    let platform_arch = cfg
        .get("architecture")
        .and_then(|v| v.as_str())
        .unwrap_or(host_arch())
        .to_string();
    let meta = rudocker_core::store::ImageMeta {
        reference: img.reference.to_string(),
        registry: img.reference.registry.clone(),
        repository: img.reference.repository.clone(),
        tag: img.reference.tag.clone(),
        manifest_digest: None,
        config_digest,
        layers,
        platform_os: platform_os.clone(),
        platform_arch: platform_arch.clone(),
    };
    store.save_image(&img.reference, meta.clone())?;
    index_image(root, &meta);
    let dest =
        rudocker_core::container::extracted_dir(root, &img.reference, &platform_os, &platform_arch);
    if dest.exists() {
        std::fs::remove_dir_all(&dest)?;
    }
    std::fs::create_dir_all(&dest)?;
    for digest in &meta.layers {
        rudocker_core::extract_layer(&store.blob_path(digest), &dest)?;
    }
    rep.images.push(img.reference.to_string());
    Ok(())
}

fn find_v1_layer(udir: &Path, tag_dir: &Path, layer_id: &str) -> Option<PathBuf> {
    [
        tag_dir.join(format!("{layer_id}.layer")),
        tag_dir.join(layer_id),
        udir.join("layers").join(format!("{layer_id}.layer")),
    ]
    .into_iter()
    .find(|p| p.is_file())
}

fn sha256_file(path: &Path) -> Result<String> {
    use sha2::Digest;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = sha2::Sha256::new();
    std::io::copy(&mut file, &mut hasher)?;
    Ok(hex::encode(hasher.finalize()))
}

fn sha256_bytes(bytes: &[u8]) -> String {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

fn verify_sha256(path: &Path, digest: &str) -> Result<()> {
    use sha2::Digest;
    let hex = digest
        .strip_prefix("sha256:")
        .ok_or_else(|| anyhow::anyhow!("digest non-sha256 : {digest}"))?;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = sha2::Sha256::new();
    std::io::copy(&mut file, &mut hasher)?;
    let got = hex::encode(hasher.finalize());
    if got != hex {
        anyhow::bail!("sha256 inattendu pour {digest} (fichier corrompu ?)");
    }
    Ok(())
}

fn host_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    }
}

// ---------------------------------------------------------------- conteneurs

struct UdockerContainer {
    id: String,
    names: Vec<String>,
    dir: PathBuf,
    image_ref: String,
}

fn discover_containers(udir: &Path) -> Result<Vec<UdockerContainer>> {
    let base = udir.join("containers");
    let mut dirs: Vec<(String, PathBuf, bool)> = Vec::new(); // (nom, chemin, est_symlink)
    for entry in std::fs::read_dir(&base)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        let is_link = std::fs::symlink_metadata(&path)?.file_type().is_symlink();
        dirs.push((name, path, is_link));
    }
    // Noms (symlinks) → cible réelle.
    let mut names_of: HashMap<String, Vec<String>> = HashMap::new();
    for (name, path, is_link) in &dirs {
        if *is_link {
            if let Ok(target) = std::fs::read_link(path) {
                let target_name = target
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                names_of.entry(target_name).or_default().push(name.clone());
            }
        }
    }
    let mut out = Vec::new();
    for (name, path, is_link) in dirs {
        if is_link {
            continue;
        }
        let image_ref = std::fs::read_to_string(path.join("imagerepo.name"))
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        if image_ref.is_empty() {
            eprintln!("avertissement: conteneur {name} sans imagerepo.name, ignoré");
            continue;
        }
        let mut names = names_of.remove(&name).unwrap_or_default();
        names.sort();
        out.push(UdockerContainer {
            id: name,
            names,
            dir: path,
            image_ref,
        });
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(out)
}

/// Entrées à ne jamais copier depuis un ROOT udocker (binds/montages hôte).
const SKIP_TOP: &[&str] = &["host-rootfs", "dev", "proc", "sys"];

#[derive(Default)]
struct CopyStats {
    /// FIFO/socket/device non copiables.
    special: u64,
    /// Fichiers/dossiers illisibles (placeholders udocker `mode 000`).
    unreadable: u64,
}

fn copy_root_filtered(src: &Path, dst: &Path, stats: &mut CopyStats) -> Result<()> {
    let mut links: HashMap<(u64, u64), PathBuf> = HashMap::new();
    copy_filtered_inner(src, dst, true, &mut links, stats)
}

/// Copie un fichier ; un fichier illisible (placeholder udocker vide en mode
/// 000) devient un fichier vide de mêmes permissions au lieu de faire échouer
/// toute la migration du conteneur.
fn copy_file_or_placeholder(
    src: &Path,
    dst: &Path,
    meta: &std::fs::Metadata,
    stats: &mut CopyStats,
) -> Result<()> {
    match std::fs::copy(src, dst) {
        Ok(_) => {
            std::fs::set_permissions(dst, meta.permissions())?;
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            std::fs::File::create(dst)
                .with_context(|| format!("création du placeholder {}", dst.display()))?;
            std::fs::set_permissions(dst, meta.permissions())?;
            stats.unreadable += 1;
            Ok(())
        }
        Err(e) => Err(e).with_context(|| format!("copie {} → {}", src.display(), dst.display())),
    }
}

fn copy_filtered_inner(
    src: &Path,
    dst: &Path,
    is_top: bool,
    links: &mut HashMap<(u64, u64), PathBuf>,
    stats: &mut CopyStats,
) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    let entries = match std::fs::read_dir(src) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            // Dossier placeholder non listable : dossier vide de mêmes perms.
            stats.unreadable += 1;
            return Ok(());
        }
        Err(e) => return Err(e).with_context(|| format!("lecture {}", src.display())),
    };
    for entry in entries {
        let entry = entry.with_context(|| format!("entrée de {}", src.display()))?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if is_top && SKIP_TOP.contains(&name_str.as_ref()) {
            continue;
        }
        let sp = entry.path();
        let dp = dst.join(&name);
        let meta = match std::fs::symlink_metadata(&sp) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                stats.unreadable += 1;
                continue;
            }
            Err(e) => return Err(e).with_context(|| format!("stat {}", sp.display())),
        };
        if meta.file_type().is_symlink() {
            let target = match std::fs::read_link(&sp) {
                Ok(target) => target,
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                    stats.unreadable += 1;
                    continue;
                }
                Err(e) => return Err(e).with_context(|| format!("readlink {}", sp.display())),
            };
            #[cfg(unix)]
            std::os::unix::fs::symlink(&target, &dp)?;
        } else if meta.is_dir() {
            copy_filtered_inner(&sp, &dp, false, links, stats)?;
            // Les permissions des dossiers (ex. /root 0700) doivent survivre.
            std::fs::set_permissions(&dp, meta.permissions())?;
        } else if meta.is_file() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let key = (meta.dev(), meta.ino());
                if let Some(first) = links.get(&key) {
                    // Android refuse les hardlinks : repli copie.
                    if std::fs::hard_link(first, &dp).is_err() {
                        copy_file_or_placeholder(first, &dp, &meta, stats)?;
                    }
                    continue;
                }
                let before = stats.unreadable;
                copy_file_or_placeholder(&sp, &dp, &meta, stats)?;
                if stats.unreadable == before {
                    links.insert(key, dp);
                }
            }
            #[cfg(not(unix))]
            {
                std::fs::copy(&sp, &dp)?;
            }
        } else {
            // FIFO/socket/device : ne pas ouvrir (un FIFO bloquerait la copie).
            stats.special += 1;
        }
    }
    // Recrée les points de montage vides (binds posés par les backends).
    if is_top {
        for d in SKIP_TOP.iter().filter(|d| **d != "host-rootfs") {
            let _ = std::fs::create_dir_all(dst.join(d));
        }
    }
    Ok(())
}

/// Vrai si `path` est un placeholder udocker vide et non lisible (mode 000).
fn is_empty_placeholder(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        match std::fs::symlink_metadata(path) {
            Ok(m) => m.is_file() && m.len() == 0 && m.permissions().mode() & 0o777 == 0,
            Err(_) => false,
        }
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Écrit un fichier récupéré en forçant temporairement une permission
/// inscriptible (le placeholder d'origine peut être en 000).
fn write_recovered(path: &Path, bytes: &[u8]) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(path)?.permissions();
        perms.set_mode(0o600);
        std::fs::set_permissions(path, perms)?;
        std::fs::write(path, bytes)?;
        let mut perms = std::fs::metadata(path)?.permissions();
        perms.set_mode(0o644);
        std::fs::set_permissions(path, perms)?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, bytes)?;
        Ok(())
    }
}

/// Retrouve, dans `/proc`, le fichier lié sur `target` (`/etc/passwd`…) par le
/// proot actif dont le rootfs est `rootfs`. udocker y place les fichiers
/// d'authentification du run courant (ils ne font pas partie de l'image).
fn find_active_bind(rootfs: &Path, target: &str) -> Option<PathBuf> {
    let wanted_root = rootfs.to_string_lossy();
    for entry in std::fs::read_dir("/proc").ok()?.flatten() {
        let pid = entry.file_name();
        let pid = pid.to_string_lossy();
        if pid.is_empty() || !pid.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(cmdline) = std::fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        if let Some(src) = bind_from_cmdline(&cmdline, &wanted_root, target) {
            return Some(src);
        }
    }
    None
}

fn bind_from_cmdline(cmdline: &[u8], wanted_root: &str, target: &str) -> Option<PathBuf> {
    let args: Vec<&[u8]> = cmdline.split(|b| *b == 0).collect();
    let has_root = args.windows(2).any(|w| {
        (w[0] == b"-r" && w[1] == wanted_root.as_bytes())
            || w[0] == format!("-r={wanted_root}").as_bytes()
    });
    if !has_root {
        return None;
    }
    for w in args.windows(2) {
        if w[0] != b"-b" {
            continue;
        }
        let bind = String::from_utf8_lossy(w[1]);
        let Some((src, dst)) = bind.rsplit_once(':') else {
            continue;
        };
        if dst == target && Path::new(src).is_file() {
            return Some(PathBuf::from(src));
        }
    }
    None
}

/// resolv.conf de l'hôte (Termux n'a pas de /etc résoluble dans les images).
fn host_resolv_conf() -> Option<Vec<u8>> {
    let mut candidates = Vec::new();
    if let Some(prefix) = std::env::var_os("PREFIX") {
        candidates.push(PathBuf::from(prefix).join("etc/resolv.conf"));
    }
    candidates.push(PathBuf::from("/etc/resolv.conf"));
    candidates
        .into_iter()
        .find_map(|p| std::fs::read(&p).ok().filter(|bytes| !bytes.is_empty()))
}

/// Remplace les placeholders vides par un contenu exploitable : resolv.conf
/// depuis l'hôte, passwd/group depuis le bind du proot actif s'il existe.
fn recover_container_placeholders(
    src_root: &Path,
    dest: &Path,
    cont_id: &str,
    rep: &mut MigrateReport,
) -> Result<()> {
    let etc = dest.join("etc");
    let resolv = etc.join("resolv.conf");
    if is_empty_placeholder(&resolv) {
        if let Some(bytes) = host_resolv_conf() {
            write_recovered(&resolv, &bytes)?;
            rep.warnings.push(format!(
                "conteneur {cont_id} : etc/resolv.conf restauré depuis l'hôte"
            ));
        } else {
            rep.warnings.push(format!(
                "conteneur {cont_id} : etc/resolv.conf vide (aucun resolv.conf hôte)"
            ));
        }
    }
    for (name, target) in [("passwd", "/etc/passwd"), ("group", "/etc/group")] {
        let path = etc.join(name);
        if !is_empty_placeholder(&path) {
            continue;
        }
        if let Some(src) = find_active_bind(src_root, target) {
            let bytes = std::fs::read(&src)
                .with_context(|| format!("lecture du bind {}", src.display()))?;
            write_recovered(&path, &bytes)?;
            rep.warnings.push(format!(
                "conteneur {cont_id} : etc/{name} restauré depuis {}",
                src.display()
            ));
        } else {
            rep.warnings.push(format!(
                "conteneur {cont_id} : etc/{name} vide (aucun bind actif ; à fournir au run)"
            ));
        }
    }
    Ok(())
}

fn migrate_container(
    root: &Path,
    _udir: &Path,
    cont: &UdockerContainer,
    dry_run: bool,
    rep: &mut MigrateReport,
) -> Result<()> {
    let img = ImageRef::parse(&cont.image_ref)
        .with_context(|| format!("référence image invalide '{}'", cont.image_ref))?;
    let mut name = cont.names.first().cloned();
    if dry_run {
        rep.containers.push((cont.id.clone(), name));
        return Ok(());
    }
    let conn = rudocker_state::open(root)?;
    if rudocker_state::resolve_container(&conn, &cont.id)?.is_some() {
        rep.warnings
            .push(format!("conteneur {} déjà présent, ignoré", cont.id));
        return Ok(());
    }
    if let Some(n) = &name {
        if let Some(other) = rudocker_state::resolve_container(&conn, n)? {
            rep.warnings.push(format!(
                "nom '{n}' déjà pris par {} : conteneur {} sans nom",
                other.id, cont.id
            ));
            name = None;
        }
    }
    let src_root = cont.dir.join("ROOT");
    if !src_root.is_dir() {
        anyhow::bail!("ROOT absent pour {}", cont.id);
    }
    let dest = rudocker_core::container::container_rootfs(root, &cont.id);
    if dest.exists() {
        std::fs::remove_dir_all(&dest)?;
    }
    let mut stats = CopyStats::default();
    copy_root_filtered(&src_root, &dest, &mut stats)?;
    if stats.special > 0 {
        rep.warnings.push(format!(
            "conteneur {} : {} fichier(s) spécial(aux) ignoré(s) (fifo/socket/device)",
            cont.id, stats.special
        ));
    }
    if stats.unreadable > 0 {
        rep.warnings.push(format!(
            "conteneur {} : {} entrée(s) illisible(s) copiée(s) en placeholder vide",
            cont.id, stats.unreadable
        ));
    }
    recover_container_placeholders(&src_root, &dest, &cont.id, rep)?;
    let spec = rudocker_core::container::ContainerSpec {
        id: cont.id.clone(),
        name: name.clone(),
        image_reference: img.to_string(),
        backend: "proot".to_string(),
        created_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0),
        // Provenance : le rootfs peut être reconstruit depuis l'image locale
        // (les couches sont ré-extraites depuis <root>/layers/).
        source: Some(rudocker_core::container::ContainerSource {
            kind: "image".to_string(),
            reference: img.to_string(),
        }),
    };
    let json = serde_json::to_string_pretty(&spec)?;
    std::fs::write(
        rudocker_core::container::container_dir(root, &cont.id).join("container.json"),
        json,
    )?;
    rudocker_state::insert_container(
        &conn,
        rudocker_state::NewContainer {
            id: &spec.id,
            name: spec.name.as_deref(),
            image_reference: &spec.image_reference,
            backend: &spec.backend,
        },
    )?;
    rep.containers.push((cont.id.clone(), name));
    Ok(())
}

/// Binaire proot du dépôt udocker (ex. proot-arm64), arch hôte d'abord.
fn find_udocker_proot(udir: &Path) -> Option<PathBuf> {
    // Termux fournit un proot patché Android (loader dans $PREFIX/libexec).
    // Il est préférable au binaire générique de l'englib udocker.
    if rudocker_core::net::is_termux() {
        if let Some(prefix) = std::env::var_os("PREFIX") {
            let p = PathBuf::from(prefix).join("bin/proot");
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let arch = std::env::consts::ARCH;
    let candidates: &[&str] = match arch {
        "aarch64" => &["proot-arm64", "proot-arm64-4_8_0", "proot-arm"],
        "x86_64" => &["proot-x86_64", "proot-x86_64-4_8_0", "proot-x86"],
        "x86" => &["proot-x86", "proot-x86-4_8_0"],
        "arm" => &["proot-arm", "proot-armel", "proot-armhf"],
        _ => &[],
    };
    let bin = udir.join("bin");
    for c in candidates {
        let p = bin.join(c);
        if p.is_file() {
            return Some(p);
        }
    }
    // Repli : tout proot-* présent.
    std::fs::read_dir(&bin).ok()?.flatten().find_map(|e| {
        let n = e.file_name().to_string_lossy().to_string();
        (n.starts_with("proot-") && e.path().is_file()).then(|| e.path())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fabrique un mini-dépôt udocker : 1 image (1 couche gzip) + 1 conteneur + nom.
    fn fake_udocker() -> (TempDirGuard, PathBuf) {
        let base = std::env::temp_dir().join(format!("rudocker-migtest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let udir = base.join("udocker");
        let tag = udir.join("repos").join("demo").join("hello").join("latest");
        std::fs::create_dir_all(&tag).unwrap();
        // Couche : /hi.txt.
        let layer_src = base.join("layer");
        std::fs::create_dir_all(&layer_src).unwrap();
        std::fs::write(layer_src.join("hi.txt"), b"hi-mig").unwrap();
        let layer_bytes = {
            let enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            let mut tar = tar::Builder::new(enc);
            tar.append_dir_all(".", &layer_src).unwrap();
            tar.into_inner().unwrap().finish().unwrap()
        };
        use sha2::Digest;
        let mut h = sha2::Sha256::new();
        h.update(&layer_bytes);
        let digest = format!("sha256:{}", hex::encode(h.finalize()));
        std::fs::write(tag.join(&digest), &layer_bytes).unwrap();
        // Config + manifest simple.
        let config = serde_json::json!({"architecture": "arm64", "os": "linux",
            "config": {"Env": ["A=1"], "Cmd": ["/bin/echo"]}});
        let config_bytes = serde_json::to_vec(&config).unwrap();
        let mut h = sha2::Sha256::new();
        h.update(&config_bytes);
        let cdigest = format!("sha256:{}", hex::encode(h.finalize()));
        std::fs::write(tag.join(&cdigest), &config_bytes).unwrap();
        std::fs::write(
            tag.join("manifest"),
            serde_json::to_vec(&serde_json::json!({
                "config": {"digest": cdigest},
                "layers": [{"digest": digest}],
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(tag.join("TAG"), b"demo/hello:latest").unwrap();
        std::fs::write(tag.join("v2"), b"").unwrap();
        // Conteneur + nom symlink.
        let cdir = udir.join("containers").join("abc123");
        let croot = cdir.join("ROOT");
        std::fs::create_dir_all(croot.join("bin")).unwrap();
        std::fs::write(croot.join("bin").join("x"), b"x").unwrap();
        std::fs::write(cdir.join("imagerepo.name"), b"demo/hello:latest").unwrap();
        std::os::unix::fs::symlink("abc123", udir.join("containers").join("myname")).unwrap();
        // faux proot.
        std::fs::create_dir_all(udir.join("bin")).unwrap();
        std::fs::write(udir.join("bin").join("proot-arm64"), b"fake").unwrap();
        (base_guard(base), udir)
    }

    struct TempDirGuard {
        path: PathBuf,
    }
    fn base_guard(path: PathBuf) -> TempDirGuard {
        TempDirGuard { path }
    }
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[tokio::test]
    async fn migre_image_et_conteneur() {
        let (_g, udir) = fake_udocker();
        let root = std::env::temp_dir().join(format!("rudocker-migroot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut rep = MigrateReport {
            images: vec![],
            containers: vec![],
            proot: None,
            warnings: vec![],
        };
        for img in discover_images(&udir).unwrap() {
            migrate_image(&root, &udir, &img, false, &mut rep).unwrap();
        }
        assert_eq!(
            rep.images,
            vec!["registry-1.docker.io/demo/hello:latest".to_string()]
        );
        assert!(root
            .join("extracted")
            .join("registry-1.docker.io")
            .join("demo")
            .join("hello")
            .join("latest-linux-arm64")
            .join("hi.txt")
            .is_file());
        // Plateforme lue depuis la config (arm64), pas l'hôte.
        let store = rudocker_core::store::Store::new(root.clone());
        let img = ImageRef::parse("demo/hello:latest").unwrap();
        let stored = store.load_image(&img).unwrap().expect("meta");
        assert_eq!(stored.meta.platform_arch, "arm64");
        for cont in discover_containers(&udir).unwrap() {
            migrate_container(&root, &udir, &cont, false, &mut rep).unwrap();
        }
        assert_eq!(rep.containers.len(), 1);
        assert_eq!(rep.containers[0].1.as_deref(), Some("myname"));
        assert!(rudocker_core::container::container_rootfs(&root, "abc123")
            .join("bin")
            .join("x")
            .is_file());
        assert!(find_udocker_proot(&udir).is_some());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tag_non_vide_prioritaire() {
        // TAG "repo:tag" prime sur le nom de dossier.
        let base = std::env::temp_dir().join(format!("rudocker-migtag-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repos = base.join("repos");
        let tag = repos.join("x").join("weird");
        std::fs::create_dir_all(&tag).unwrap();
        std::fs::write(tag.join("TAG"), b"demo/hello:latest").unwrap();
        std::fs::write(tag.join("manifest"), b"{}").unwrap();
        let imgs = discover_images(&base).unwrap();
        assert_eq!(imgs.len(), 1);
        assert_eq!(imgs[0].reference.repository, "demo/hello");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn tag_absolu_udocker_ignore() {
        // Termux/udocker écrit un chemin absolu dans TAG : ne pas le prendre
        // pour une référence (sinon registry-1.docker.io//data/...).
        let base = std::env::temp_dir().join(format!("rudocker-migtagabs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let tag = base.join("repos").join("pinors").join("cli").join("latest");
        std::fs::create_dir_all(&tag).unwrap();
        std::fs::write(
            tag.join("TAG"),
            b"/data/data/com.termux/files/home/.udocker/repos/pinors/cli:latest",
        )
        .unwrap();
        std::fs::write(tag.join("manifest"), b"{}").unwrap();
        let imgs = discover_images(&base).unwrap();
        assert_eq!(imgs.len(), 1);
        assert_eq!(imgs[0].reference.repository, "pinors/cli");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn migre_image_v1_locale() {
        let base = std::env::temp_dir().join(format!("rudocker-migv1-{}", std::process::id()));
        let root = base.join("root");
        let tag = base
            .join("udocker")
            .join("repos")
            .join("localhost")
            .join("local")
            .join("latest");
        std::fs::create_dir_all(&tag).unwrap();
        // Deux couches tar non compressées, appliquées base puis sommet.
        let layer = |name: &str, file: &str, body: &[u8]| {
            let path = tag.join(format!("{name}.layer"));
            let mut b = tar::Builder::new(std::fs::File::create(&path).unwrap());
            let mut h = tar::Header::new_gnu();
            h.set_size(body.len() as u64);
            h.set_mode(0o644);
            h.set_path(file).unwrap();
            h.set_cksum();
            b.append_data(&mut h, file, body).unwrap();
            b.finish().unwrap();
            path
        };
        let base_id = "a".repeat(64);
        let top_id = "b".repeat(64);
        layer(&base_id, "base.txt", b"base");
        layer(&top_id, "top.txt", b"top");
        // ancestry = sommet → base (udocker applique reversed()).
        std::fs::write(
            tag.join("ancestry"),
            serde_json::to_vec(&vec![top_id.clone(), base_id.clone()]).unwrap(),
        )
        .unwrap();
        std::fs::write(
            tag.join("container.json"),
            serde_json::to_vec(&serde_json::json!({
                "architecture": "arm64", "os": "linux",
                "config": {"Env": ["A=1"], "Cmd": ["/bin/sh"]}
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(tag.join("v1"), b"").unwrap();
        std::fs::write(tag.join("TAG"), b"localhost/local:latest").unwrap();

        let udir = base.join("udocker");
        let mut rep = MigrateReport {
            images: vec![],
            containers: vec![],
            proot: None,
            warnings: vec![],
        };
        for img in discover_images(&udir).unwrap() {
            migrate_image(&root, &udir, &img, false, &mut rep).unwrap();
        }
        assert_eq!(rep.images.len(), 1);
        let store = rudocker_core::store::Store::new(root.clone());
        let img = ImageRef::parse("localhost/local:latest").unwrap();
        let stored = store.load_image(&img).unwrap().expect("meta");
        assert_eq!(stored.meta.layers.len(), 2);
        let extracted = rudocker_core::container::extracted_dir(
            &root,
            &img,
            &stored.meta.platform_os,
            &stored.meta.platform_arch,
        );
        assert_eq!(std::fs::read(extracted.join("base.txt")).unwrap(), b"base");
        assert_eq!(std::fs::read(extracted.join("top.txt")).unwrap(), b"top");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn fichier_illisible_copie_en_placeholder() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("rudocker-migperm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let src = base.join("src");
        let dst = base.join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("secret"), b"secret").unwrap();
        std::fs::set_permissions(src.join("secret"), std::fs::Permissions::from_mode(0o000))
            .unwrap();
        // Lancé en root, la permission est contournée : scénario non testable.
        if std::fs::read(src.join("secret")).is_ok() {
            let _ = std::fs::remove_dir_all(&base);
            return;
        }
        let mut stats = CopyStats::default();
        copy_root_filtered(&src, &dst, &mut stats).unwrap();
        assert_eq!(stats.unreadable, 1);
        let md = std::fs::symlink_metadata(dst.join("secret")).unwrap();
        assert_eq!(md.len(), 0);
        assert_eq!(md.permissions().mode() & 0o777, 0);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn dossier_illisible_copie_en_dossier_vide() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("rudocker-migdirperm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let src = base.join("src");
        let dst = base.join("dst");
        std::fs::create_dir_all(src.join("locked")).unwrap();
        std::fs::write(src.join("locked").join("x"), b"x").unwrap();
        std::fs::set_permissions(src.join("locked"), std::fs::Permissions::from_mode(0o000))
            .unwrap();
        if std::fs::read_dir(src.join("locked")).is_ok() {
            let _ = std::fs::remove_dir_all(&base);
            return;
        }
        let mut stats = CopyStats::default();
        copy_root_filtered(&src, &dst, &mut stats).unwrap();
        assert_eq!(stats.unreadable, 1);
        let md = std::fs::symlink_metadata(dst.join("locked")).unwrap();
        assert!(md.is_dir());
        assert_eq!(md.permissions().mode() & 0o777, 0);
        // Rendre le dossier supprimable (il est en 000 par fidélité).
        std::fs::set_permissions(dst.join("locked"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn bind_extrait_de_la_cmdline_proot() {
        let base = std::env::temp_dir().join(format!("rudocker-migbind-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let passwd = base.join("passwd");
        let group = base.join("group");
        std::fs::write(&passwd, b"root:x:0:0::/:/bin/sh\n").unwrap();
        std::fs::write(&group, b"root:x:0:\n").unwrap();
        let root = "/home/u/.udocker/containers/abc/ROOT";
        let cmdline = format!(
            "proot\0-r\0{root}\0-b\0{}:/etc/passwd\0-b\0{}:/etc/group\0",
            passwd.display(),
            group.display()
        );
        let cmdline = cmdline.as_bytes();
        assert_eq!(
            bind_from_cmdline(cmdline, root, "/etc/passwd").as_deref(),
            Some(passwd.as_path())
        );
        assert_eq!(
            bind_from_cmdline(cmdline, root, "/etc/group").as_deref(),
            Some(group.as_path())
        );
        // Mauvais rootfs : aucun bind.
        assert_eq!(
            bind_from_cmdline(cmdline, "/autre/ROOT", "/etc/passwd"),
            None
        );
        // Forme `-r=<rootfs>`.
        let eq = format!("proot\0-r={root}\0-b\0{}:/etc/passwd\0", passwd.display());
        assert_eq!(
            bind_from_cmdline(eq.as_bytes(), root, "/etc/passwd"),
            Some(passwd)
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}
