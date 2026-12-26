//! Palier 0 (`direct`) : exécution sans privilèges, sans proot ni namespaces.
//!
//! Sans traduction de chemins (ptrace) ni namespaces noyau, un processus ne
//! peut pas voir le rootfs comme `/`. Ce backend exécute donc directement le
//! binaire du rootfs (chemin résolu dans le rootfs), avec le répertoire de
//! travail dans le rootfs et un environnement filtré. Les chemins absolus
//! ouverts par l'invité restent ceux de l'hôte : c'est une dégradation
//! explicite, jamais un contournement des restrictions.
//!
//! Les binds ne peuvent pas être redirigés : seuls les binds identiques
//! (`hôte == conteneur`) sont acceptés ; les autres sont refusés avec un
//! message clair (palier proot/natif requis).

use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum DirectError {
    #[error("palier 0 (direct) : bind {0}:{1} impossible sans traduction de chemins (palier 1 proot ou natif requis)")]
    BindUnsupported(String, String),
    #[error("palier 0 (direct) : commande vide")]
    EmptyCommand,
    #[error("palier 0 (direct) : programme introuvable dans le rootfs ({0})")]
    ProgramNotFound(String),
    #[error("palier 0 (direct) : répertoire de travail invalide ({0})")]
    BadWorkdir(String),
    #[error("palier 0 (direct) : argument contient un octet nul")]
    BadArgument,
    #[error("io: {0}")]
    Io(String),
}

impl From<std::io::Error> for DirectError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e.to_string())
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DirectOptions {
    pub binds: Vec<(String, String)>,
    pub workdir: Option<String>,
    pub env: Vec<(String, String)>,
    pub user: String,
    pub hostname: String,
}

/// Lancement résolu dans le rootfs (sérialisable pour le helper `__direct-exec`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirectLaunch {
    pub program: PathBuf,
    /// argv complet : `[argv0_invité, args...]`.
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    pub env: Vec<(String, String)>,
    pub warnings: Vec<String>,
}

/// Résout un chemin dans le rootfs en suivant les liens (les cibles absolues
/// restent dans le rootfs). Même logique que le backend proot.
fn resolve_in_rootfs(rootfs: &Path, mut path: PathBuf) -> Option<PathBuf> {
    for _ in 0..16 {
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let target = std::fs::read_link(&path).ok()?;
                path = if target.is_absolute() {
                    rootfs.join(target.strip_prefix("/").unwrap_or(&target))
                } else {
                    path.parent()?.join(target)
                };
            }
            Ok(_) => return Some(path),
            Err(_) => return None,
        }
    }
    None
}

fn which_in_rootfs(rootfs: &Path, prog: &str, path_env: &str) -> Option<PathBuf> {
    if prog.contains('/') {
        let rel = prog.trim_start_matches('/');
        return resolve_in_rootfs(rootfs, rootfs.join(rel));
    }
    for dir in path_env.split(':').filter(|d| !d.is_empty()) {
        let candidate = rootfs.join(dir.trim_start_matches('/')).join(prog);
        if let Some(p) = resolve_in_rootfs(rootfs, candidate) {
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

fn safe_workdir(workdir: Option<&str>) -> Result<String, DirectError> {
    let raw = workdir.unwrap_or("/");
    let raw = if raw.is_empty() { "/" } else { raw };
    if !raw.starts_with('/') {
        return Err(DirectError::BadWorkdir(raw.to_string()));
    }
    let mut clean = PathBuf::from("/");
    for comp in Path::new(raw).components() {
        match comp {
            Component::RootDir => {}
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            _ => return Err(DirectError::BadWorkdir(raw.to_string())),
        }
    }
    Ok(clean.to_string_lossy().to_string())
}

/// Environnement par défaut du palier 0 (pas d'héritage de l'environnement hôte).
fn base_env(opts: &DirectOptions) -> Vec<(String, String)> {
    let user = opts.user.trim();
    let root_user = user.is_empty() || user == "root" || user == "0" || user.starts_with("0:");
    let mut env = vec![
        (
            "PATH".to_string(),
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_string(),
        ),
        (
            "HOME".to_string(),
            if root_user { "/root" } else { "/" }.to_string(),
        ),
        ("RUDOCKER_TIER".to_string(), "direct".to_string()),
    ];
    if !opts.hostname.is_empty() {
        env.push(("HOSTNAME".to_string(), opts.hostname.clone()));
    }
    for (k, v) in &opts.env {
        if let Some(slot) = env.iter_mut().find(|(ek, _)| ek == k) {
            slot.1 = v.clone();
        } else {
            env.push((k.clone(), v.clone()));
        }
    }
    env
}

/// Prépare un lancement direct : validation des binds, résolution du binaire
/// et du répertoire de travail dans le rootfs, environnement filtré.
pub fn prepare(
    rootfs: &Path,
    opts: &DirectOptions,
    cmd: &[String],
) -> Result<DirectLaunch, DirectError> {
    if cmd.is_empty() {
        return Err(DirectError::EmptyCommand);
    }
    let mut warnings = Vec::new();
    for (h, c) in &opts.binds {
        if h != c {
            return Err(DirectError::BindUnsupported(h.clone(), c.clone()));
        }
        warnings.push(format!(
            "palier 0 (direct) : bind {h}:{c} laissé tel quel (même chemin hôte/conteneur, aucune isolation)"
        ));
    }
    let env = base_env(opts);
    let path_env = env
        .iter()
        .find(|(k, _)| k == "PATH")
        .map(|(_, v)| v.as_str())
        .unwrap_or("/bin:/usr/bin");
    let program = which_in_rootfs(rootfs, &cmd[0], path_env)
        .filter(|p| p.is_file())
        .ok_or_else(|| DirectError::ProgramNotFound(cmd[0].clone()))?;
    let wd = safe_workdir(opts.workdir.as_deref())?;
    let cwd = rootfs.join(wd.trim_start_matches('/'));
    if !cwd.is_dir() {
        std::fs::create_dir_all(&cwd)
            .map_err(|e| DirectError::Io(format!("workdir {} : {e}", cwd.display())))?;
    }
    let mut argv = Vec::with_capacity(cmd.len());
    argv.push(cmd[0].clone());
    argv.extend(cmd[1..].iter().cloned());
    Ok(DirectLaunch {
        program,
        argv,
        cwd,
        env,
        warnings,
    })
}

/// Variante argv (sans cwd/env) pour les appelants qui n'ont pas besoin du
/// contexte (tests, affichage).
pub fn build_argv(
    rootfs: &Path,
    opts: &DirectOptions,
    cmd: &[String],
) -> Result<Vec<String>, DirectError> {
    let launch = prepare(rootfs, opts, cmd)?;
    let mut argv = vec![launch.program.to_string_lossy().to_string()];
    argv.extend(launch.argv);
    Ok(argv)
}

/// Remplace le processus courant par le programme invité.
#[cfg(unix)]
pub fn exec_launch(launch: &DirectLaunch) -> Result<(), DirectError> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let cstr = |s: &str| CString::new(s).map_err(|_| DirectError::BadArgument);
    let prog = CString::new(launch.program.as_os_str().as_bytes())
        .map_err(|_| DirectError::BadArgument)?;
    let args: Vec<CString> = launch
        .argv
        .iter()
        .map(|a| cstr(a))
        .collect::<Result<_, _>>()?;
    let envs: Vec<CString> = launch
        .env
        .iter()
        .map(|(k, v)| cstr(&format!("{k}={v}")))
        .collect::<Result<_, _>>()?;
    let mut argv_ptrs: Vec<*const libc::c_char> = args.iter().map(|c| c.as_ptr()).collect();
    argv_ptrs.push(std::ptr::null());
    let mut env_ptrs: Vec<*const libc::c_char> = envs.iter().map(|c| c.as_ptr()).collect();
    env_ptrs.push(std::ptr::null());
    if let Err(e) = std::env::set_current_dir(&launch.cwd) {
        return Err(DirectError::Io(format!(
            "chdir {} : {e}",
            launch.cwd.display()
        )));
    }
    // SAFETY: execve remplace le processus ; pointeurs valides jusqu'à l'appel.
    unsafe {
        libc::execve(prog.as_ptr(), argv_ptrs.as_ptr(), env_ptrs.as_ptr());
    }
    Err(DirectError::Io(format!(
        "exec {} : {}",
        launch.program.display(),
        std::io::Error::last_os_error()
    )))
}

#[cfg(not(unix))]
pub fn exec_launch(_launch: &DirectLaunch) -> Result<(), DirectError> {
    Err(DirectError::Io("système non unix".to_string()))
}

/// Exécute au premier plan (CLI `run`/`exec`), stdio hérités.
pub async fn run(rootfs: &Path, opts: &DirectOptions, cmd: &[String]) -> Result<i32, DirectError> {
    let launch = prepare(rootfs, opts, cmd)?;
    for w in &launch.warnings {
        eprintln!("{w}");
    }
    let mut c = tokio::process::Command::new(&launch.program);
    #[cfg(unix)]
    {
        c.arg0(&launch.argv[0]);
    }
    c.args(launch.argv.iter().skip(1));
    c.current_dir(&launch.cwd);
    c.env_clear();
    for (k, v) in &launch.env {
        c.env(k, v);
    }
    let status = c
        .status()
        .await
        .map_err(|e| DirectError::Io(format!("spawn {} : {e}", launch.program.display())))?;
    Ok(crate::procutil::exit_code(status))
}

/// Écrit la spec du helper dans le dossier du conteneur (mode 0600).
pub fn write_helper_spec(
    rootfs: &Path,
    opts: &DirectOptions,
    cmd: &[String],
) -> Result<PathBuf, DirectError> {
    let dir = rootfs.parent().unwrap_or(rootfs);
    std::fs::create_dir_all(dir)?;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let path = dir.join(format!("direct-{}-{nanos}.json", std::process::id()));
    let spec = DirectSpec {
        rootfs: rootfs.to_path_buf(),
        opts: opts.clone(),
        cmd: cmd.to_vec(),
    };
    let data = serde_json::to_vec(&spec)
        .map_err(|e| DirectError::Io(format!("spec direct JSON : {e}")))?;
    write_private(&path, &data)?;
    Ok(path)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirectSpec {
    pub rootfs: PathBuf,
    pub opts: DirectOptions,
    pub cmd: Vec<String>,
}

fn write_private(path: &Path, data: &[u8]) -> Result<(), DirectError> {
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    f.write_all(data)?;
    Ok(())
}

/// Construit l'argv du helper `__direct-exec` (utilisé par le démon/superviseur).
pub fn helper_argv(
    exe: &Path,
    rootfs: &Path,
    opts: &DirectOptions,
    cmd: &[String],
) -> Result<Vec<String>, String> {
    // Valide tout de suite pour échouer dans l'appelant (et non en tâche de fond).
    prepare(rootfs, opts, cmd).map_err(|e| e.to_string())?;
    let spec = write_helper_spec(rootfs, opts, cmd).map_err(|e| e.to_string())?;
    Ok(vec![
        exe.to_string_lossy().to_string(),
        "__direct-exec".to_string(),
        spec.to_string_lossy().to_string(),
    ])
}

/// Point d'entrée du helper caché `rudocker __direct-exec <spec>`.
///
/// Reste vivant comme parent de l'invité (comme proot) : son argv conserve le
/// chemin de la spec sous le dossier du conteneur, ce qui permet à
/// `runtime::container_pids` de retrouver/arrêter le conteneur.
pub fn init_helper(spec_path: &Path) -> ! {
    let result = (|| -> Result<i32, DirectError> {
        let data = std::fs::read(spec_path)?;
        let _ = std::fs::remove_file(spec_path);
        let spec: DirectSpec = serde_json::from_slice(&data)
            .map_err(|e| DirectError::Io(format!("spec direct : {e}")))?;
        let launch = prepare(&spec.rootfs, &spec.opts, &spec.cmd)?;
        for w in &launch.warnings {
            eprintln!("{w}");
        }
        #[cfg(unix)]
        {
            crate::procutil::install_handlers();
            // SAFETY: fork dans un helper mono-thread (avant runtime tokio).
            let child = unsafe { libc::fork() };
            if child < 0 {
                return Err(DirectError::Io(format!(
                    "fork : {}",
                    std::io::Error::last_os_error()
                )));
            }
            if child == 0 {
                // SAFETY: prctl standard.
                unsafe {
                    libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                }
                if let Err(e) = exec_launch(&launch) {
                    eprintln!("rudocker direct : {e}");
                    std::process::exit(126);
                }
            }
            Ok(crate::procutil::wait_forward(child))
        }
        #[cfg(not(unix))]
        {
            exec_launch(&launch)?;
            Ok(126)
        }
    })();
    match result {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("rudocker direct : {e}");
            std::process::exit(126);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rootfs(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("rudocker-direct-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::create_dir_all(dir.join("app")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let p = dir.join("bin/sh");
            std::fs::write(&p, b"#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        dir
    }

    #[test]
    fn resout_programme_et_workdir_dans_rootfs() {
        let r = rootfs("resolve");
        let opts = DirectOptions {
            workdir: Some("/app".into()),
            user: "root".into(),
            hostname: "demo".into(),
            ..Default::default()
        };
        let launch = prepare(&r, &opts, &["/bin/sh".into(), "-c".into(), "true".into()]).unwrap();
        assert_eq!(launch.program, r.join("bin/sh"));
        assert_eq!(launch.cwd, r.join("app"));
        assert_eq!(launch.argv[0], "/bin/sh");
        assert!(launch
            .env
            .iter()
            .any(|(k, v)| k == "PATH" && v.contains("/bin")));
        assert!(launch
            .env
            .iter()
            .any(|(k, v)| k == "RUDOCKER_TIER" && v == "direct"));
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn refuse_bind_redirige_et_fichier_absent() {
        let r = rootfs("binds");
        let opts = DirectOptions {
            binds: vec![("/tmp".into(), "/data".into())],
            ..Default::default()
        };
        let err = prepare(&r, &opts, &["/bin/sh".into()]).unwrap_err();
        assert!(matches!(err, DirectError::BindUnsupported(_, _)));
        let opts = DirectOptions::default();
        let err = prepare(&r, &opts, &["/bin/absent".into()]).unwrap_err();
        assert!(matches!(err, DirectError::ProgramNotFound(_)));
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn refuser_workdir_evasion() {
        let r = rootfs("wd");
        let opts = DirectOptions {
            workdir: Some("/../etc".into()),
            ..Default::default()
        };
        let err = prepare(&r, &opts, &["/bin/sh".into()]).unwrap_err();
        assert!(matches!(err, DirectError::BadWorkdir(_)));
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn bind_meme_chemin_accepte() {
        let r = rootfs("samebind");
        let opts = DirectOptions {
            binds: vec![("/tmp".into(), "/tmp".into())],
            ..Default::default()
        };
        let launch = prepare(&r, &opts, &["/bin/sh".into()]).unwrap();
        assert!(!launch.warnings.is_empty());
        let _ = std::fs::remove_dir_all(&r);
    }
}
