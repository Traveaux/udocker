//! Palier 2/3/4 : ordonnanceur natif embarqué (`native`), sans binaire externe.
//!
//! - Palier 2 (`userns`) : user namespace (uid 0 → euid), mount/PID/UTS/IPC
//!   namespaces, pivot_root, /proc /sys /dev et binds.
//! - Palier 3 (`userns_cgroup`) : idem + cgroups v2 délégués (limites dures).
//! - Palier 4 (`root`) : euid 0 + CAP_SYS_ADMIN, sans user namespace.
//!
//! Le travail se fait dans le helper caché `rudocker __internal-init <spec>`
//! (processus mono-thread, fork sûr). Un mini-init PID 1 (« A ») monte le
//! rootfs puis lance l'invité (« B ») et relaie les signaux ; le helper
//! parent relaie aussi les signaux et applique les cgroups au PID de A.
//!
//! Aucune escalade : si le palier requis n'est pas disponible, erreur
//! explicite (jamais de repli silencieux vers un autre mécanisme).

use crate::tier::Tier;
use serde::{Deserialize, Serialize};
use std::ffi::CString;
use std::path::{Component, Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum NativeError {
    #[error("palier natif indisponible : {0}")]
    Unavailable(String),
    #[error("io: {0}")]
    Io(String),
    #[error("montage: {0}")]
    Mount(String),
    #[error("argument invalide: {0}")]
    Bad(String),
}

impl From<std::io::Error> for NativeError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e.to_string())
    }
}

/// Limites de ressources (cgroups v2) au format Docker HostConfig.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct NativeResources {
    pub memory_limit: Option<i64>,
    pub memory_swap: Option<i64>,
    pub cpu_quota: Option<i64>,
    pub cpu_period: Option<u64>,
    pub cpu_shares: Option<u64>,
    pub pids_limit: Option<i64>,
}

impl NativeResources {
    pub fn any(&self) -> bool {
        self.memory_limit.is_some()
            || self.memory_swap.is_some()
            || self.cpu_quota.is_some()
            || self.cpu_period.is_some()
            || self.cpu_shares.is_some()
            || self.pids_limit.is_some()
    }
}

/// Options complètes du runtime natif (sérialisées dans la spec du helper).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativeOptions {
    pub rootfs: PathBuf,
    pub cmd: Vec<String>,
    pub env: Vec<(String, String)>,
    pub workdir: Option<String>,
    pub hostname: String,
    pub binds: Vec<(String, String)>,
    pub user: String,
    pub tier: Tier,
    pub id: String,
    pub resources: NativeResources,
    pub no_new_privs: bool,
    pub readonly_rootfs: bool,
}

impl Default for NativeOptions {
    fn default() -> Self {
        Self {
            rootfs: PathBuf::new(),
            cmd: Vec::new(),
            env: Vec::new(),
            workdir: None,
            hostname: String::new(),
            binds: Vec::new(),
            user: String::new(),
            tier: Tier::UserNs,
            id: String::new(),
            resources: NativeResources::default(),
            no_new_privs: true,
            readonly_rootfs: false,
        }
    }
}

/// Parse `user` Docker ("", "root", "0", "1000", "1000:1000").
pub fn parse_user_ids(user: &str) -> (u32, u32) {
    let user = user.trim();
    if user.is_empty() || user == "root" {
        return (0, 0);
    }
    let (u, g) = match user.split_once(':') {
        Some((a, b)) => (a, b),
        None => (user, user),
    };
    let parse = |s: &str, fb: u32| -> u32 {
        if s.is_empty() || s == "root" {
            0
        } else {
            s.parse().unwrap_or(fb)
        }
    };
    let uid = parse(u, 0);
    let gid = parse(g, uid);
    (uid, gid)
}

fn safe_workdir(workdir: Option<&str>) -> Result<String, NativeError> {
    let raw = workdir.unwrap_or("/");
    let raw = if raw.is_empty() { "/" } else { raw };
    if !raw.starts_with('/') {
        return Err(NativeError::Bad(format!(
            "workdir doit être absolu : {raw}"
        )));
    }
    let mut clean = PathBuf::from("/");
    for comp in Path::new(raw).components() {
        match comp {
            Component::RootDir => {}
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            _ => {
                return Err(NativeError::Bad(format!(
                    "workdir contient un composant interdit : {raw}"
                )))
            }
        }
    }
    Ok(clean.to_string_lossy().to_string())
}

/// Environnement filtré du conteneur (pas d'héritage de l'hôte).
pub fn base_env(hostname: &str, user: &str, extra: &[(String, String)]) -> Vec<(String, String)> {
    let (uid, _) = parse_user_ids(user);
    let mut env = vec![
        (
            "PATH".to_string(),
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_string(),
        ),
        (
            "HOME".to_string(),
            if uid == 0 { "/root" } else { "/" }.to_string(),
        ),
        ("RUDOCKER_TIER".to_string(), "native".to_string()),
    ];
    if !hostname.is_empty() {
        env.push(("HOSTNAME".to_string(), hostname.to_string()));
    }
    for (k, v) in extra {
        if let Some(slot) = env.iter_mut().find(|(ek, _)| ek == k) {
            slot.1 = v.clone();
        } else {
            env.push((k.clone(), v.clone()));
        }
    }
    env
}

/// Construit l'argv du helper (écrit la spec dans le dossier du conteneur).
pub fn helper_argv(exe: &Path, opts: &NativeOptions) -> Result<Vec<String>, String> {
    if opts.tier < Tier::UserNs {
        return Err(format!(
            "palier natif requis (palier courant : {})",
            opts.tier
        ));
    }
    if opts.cmd.is_empty() {
        return Err("commande vide pour le backend natif".into());
    }
    let spec = write_spec(opts).map_err(|e| e.to_string())?;
    Ok(vec![
        exe.to_string_lossy().to_string(),
        "__internal-init".to_string(),
        spec.to_string_lossy().to_string(),
    ])
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct NativeSpecFile {
    opts: NativeOptions,
}

fn write_spec(opts: &NativeOptions) -> Result<PathBuf, NativeError> {
    let dir = opts.rootfs.parent().unwrap_or(&opts.rootfs);
    std::fs::create_dir_all(dir)?;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let path = dir.join(format!("native-{}-{nanos}.json", std::process::id()));
    let data = serde_json::to_vec(&NativeSpecFile { opts: opts.clone() })
        .map_err(|e| NativeError::Io(format!("spec native JSON : {e}")))?;
    write_private(&path, &data)?;
    Ok(path)
}

fn write_private(path: &Path, data: &[u8]) -> Result<(), NativeError> {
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

/// Exécute le helper au premier plan (CLI `run`/`exec`).
pub async fn run_foreground(exe: &Path, opts: &NativeOptions) -> Result<i32, NativeError> {
    let argv = helper_argv(exe, opts).map_err(NativeError::Unavailable)?;
    let status = tokio::process::Command::new(&argv[0])
        .args(&argv[1..])
        .status()
        .await
        .map_err(|e| NativeError::Io(format!("spawn helper natif : {e}")))?;
    Ok(crate::procutil::exit_code(status))
}

/// Point d'entrée du helper caché `rudocker __internal-init <spec>`.
pub fn init_helper(spec_path: &Path) -> ! {
    match real_init_helper(spec_path) {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("rudocker native : {e}");
            std::process::exit(125);
        }
    }
}

fn real_init_helper(spec_path: &Path) -> Result<i32, NativeError> {
    let data = std::fs::read(spec_path)?;
    let _ = std::fs::remove_file(spec_path);
    let spec: NativeSpecFile =
        serde_json::from_slice(&data).map_err(|e| NativeError::Io(format!("spec native : {e}")))?;
    run_sandbox(spec.opts)
}

#[cfg(not(target_os = "linux"))]
fn run_sandbox(_opts: NativeOptions) -> Result<i32, NativeError> {
    Err(NativeError::Unavailable(
        "namespaces Linux requis".to_string(),
    ))
}

#[cfg(target_os = "linux")]
fn run_sandbox(opts: NativeOptions) -> Result<i32, NativeError> {
    run_sandbox_linux(opts)
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;

    pub(super) fn run_sandbox_linux(opts: NativeOptions) -> Result<i32, NativeError> {
        let rootfs = std::fs::canonicalize(&opts.rootfs)
            .map_err(|e| NativeError::Io(format!("rootfs {} : {e}", opts.rootfs.display())))?;
        let mut opts = opts;
        opts.rootfs = rootfs.clone();
        let (uid, gid) = parse_user_ids(&opts.user);
        // SAFETY: geteuid/getegid sans précondition.
        let euid = unsafe { libc::geteuid() };
        let userns = opts.tier != Tier::Root;
        if !userns && euid != 0 {
            return Err(NativeError::Unavailable(format!(
                "palier root exige euid 0 (actuel {euid})"
            )));
        }

        // Pipe de synchronisation parent → A : le parent (resté dans le
        // user namespace et le mount namespace de l'hôte) applique les
        // cgroups au PID hôte de A avant que A ne crée le conteneur.
        let mut fds = [0i32; 2];
        // SAFETY: pipe sur tableau de 2 fd.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(NativeError::Io(format!(
                "pipe : {}",
                std::io::Error::last_os_error()
            )));
        }
        let (rd, wr) = (fds[0], fds[1]);
        // SAFETY: fork dans un helper mono-thread.
        let a_pid = unsafe { libc::fork() };
        if a_pid < 0 {
            return Err(NativeError::Io(format!(
                "fork : {}",
                std::io::Error::last_os_error()
            )));
        }
        if a_pid == 0 {
            // Enfant A : crée userns + pidns, attend le parent, puis PID 1.
            // SAFETY: close/read/prctl standards.
            unsafe {
                libc::close(wr);
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            }
            let code = match child_a(opts, rd, uid, gid, userns) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("rudocker native (init) : {e}");
                    125
                }
            };
            std::process::exit(code);
        }

        // Parent : applique les cgroups au PID hôte de A, puis débloque A.
        // SAFETY: close/signal/write standards.
        unsafe {
            libc::close(rd);
            libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        }
        let (cg_path, warnings) = apply_cgroups(&opts, a_pid as u32);
        for w in warnings {
            eprintln!("{w}");
        }
        // SAFETY: write 1 octet sur le pipe.
        unsafe {
            let byte = 1u8;
            libc::write(wr, &byte as *const u8 as *const libc::c_void, 1);
            libc::close(wr);
        }
        crate::procutil::install_handlers();
        let code = crate::procutil::wait_forward(a_pid);
        if let Some(cg) = cg_path {
            let _ = std::fs::remove_dir(&cg);
        }
        let _ = rootfs;
        Ok(code)
    }

    /// Processus A : user namespace + mapping, pid namespace, fork de B (PID 1).
    fn child_a(
        opts: NativeOptions,
        rd: libc::c_int,
        uid: u32,
        gid: u32,
        userns: bool,
    ) -> Result<i32, NativeError> {
        // SAFETY: geteuid/getegid sans précondition.
        let euid = unsafe { libc::geteuid() };
        let egid = unsafe { libc::getegid() };
        if userns {
            unshare(libc::CLONE_NEWUSER)?;
            let _ = std::fs::write("/proc/self/setgroups", "deny");
            std::fs::write("/proc/self/uid_map", format!("{uid} {euid} 1\n"))
                .map_err(|e| NativeError::Unavailable(format!("uid_map : {e}")))?;
            std::fs::write("/proc/self/gid_map", format!("{gid} {egid} 1\n"))
                .map_err(|e| NativeError::Unavailable(format!("gid_map : {e}")))?;
        }
        unshare(libc::CLONE_NEWPID)?;
        // Attend que le parent ait déplacé A dans le cgroup.
        // SAFETY: read/close standards sur le pipe.
        unsafe {
            let mut byte = 0u8;
            loop {
                let n = libc::read(rd, &mut byte as *mut u8 as *mut libc::c_void, 1);
                if n >= 0 {
                    break;
                }
                if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                    break;
                }
            }
            libc::close(rd);
        }
        crate::procutil::install_handlers();
        // SAFETY: fork dans un helper mono-thread.
        let b_pid = unsafe { libc::fork() };
        if b_pid < 0 {
            return Err(NativeError::Io(format!(
                "fork PID 1 : {}",
                std::io::Error::last_os_error()
            )));
        }
        if b_pid == 0 {
            // B : PID 1 du nouveau namespace PID.
            // SAFETY: prctl standard.
            unsafe {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            }
            let code = match init_role(&opts) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("rudocker native (init) : {e}");
                    125
                }
            };
            std::process::exit(code);
        }
        Ok(crate::procutil::wait_forward(b_pid))
    }

    fn init_role(opts: &NativeOptions) -> Result<i32, NativeError> {
        // PID 1 du nouveau namespace PID : crée sa propre vue mount/UTS/IPC.
        unshare(libc::CLONE_NEWNS | libc::CLONE_NEWUTS | libc::CLONE_NEWIPC)?;
        let wd = safe_workdir(opts.workdir.as_deref())?;
        let wd_host = opts.rootfs.join(wd.trim_start_matches('/'));
        if !wd_host.is_dir() {
            std::fs::create_dir_all(&wd_host)
                .map_err(|e| NativeError::Io(format!("workdir {} : {e}", wd_host.display())))?;
        }
        let warnings = setup_mounts(opts)?;
        for w in warnings {
            eprintln!("{w}");
        }
        // Descend en utilisateur demandé (déjà positionné dans l'userns).
        let (uid, gid) = parse_user_ids(&opts.user);
        // SAFETY: geteuid/getegid sans précondition.
        let cur_uid = unsafe { libc::geteuid() };
        let cur_gid = unsafe { libc::getegid() };
        if cur_uid != uid || cur_gid != gid {
            // SAFETY: setgroups/setgid/setuid après montages.
            unsafe {
                if libc::setgroups(0, std::ptr::null()) != 0 {
                    return Err(NativeError::Unavailable(format!(
                        "setgroups : {}",
                        std::io::Error::last_os_error()
                    )));
                }
                if libc::setgid(gid) != 0 || libc::setuid(uid) != 0 {
                    return Err(NativeError::Unavailable(format!(
                        "setuid/setgid {uid}:{gid} : {}",
                        std::io::Error::last_os_error()
                    )));
                }
            }
        }
        if opts.no_new_privs {
            // SAFETY: prctl standard.
            unsafe {
                libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0);
            }
        }
        // Mini-init PID 1 : relaie les signaux vers l'invité B.
        crate::procutil::install_handlers();
        // SAFETY: fork dans un helper mono-thread.
        let b_pid = unsafe { libc::fork() };
        if b_pid < 0 {
            return Err(NativeError::Io(format!(
                "fork invité : {}",
                std::io::Error::last_os_error()
            )));
        }
        if b_pid == 0 {
            // SAFETY: prctl standard.
            unsafe {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            }
            exec_guest(opts, &wd);
        }
        Ok(crate::procutil::wait_forward(b_pid))
    }

    fn cstr(s: &str) -> Result<CString, NativeError> {
        CString::new(s).map_err(|_| NativeError::Bad(format!("octet nul dans {s}")))
    }

    fn cpath(p: &Path) -> Result<CString, NativeError> {
        CString::new(p.to_string_lossy().as_bytes().to_vec())
            .map_err(|_| NativeError::Bad(format!("octet nul dans {}", p.display())))
    }

    fn unshare(flags: libc::c_int) -> Result<(), NativeError> {
        // SAFETY: unshare standard.
        if unsafe { libc::unshare(flags) } != 0 {
            return Err(NativeError::Unavailable(format!(
                "unshare(0x{flags:x}) : {}",
                std::io::Error::last_os_error()
            )));
        }
        Ok(())
    }

    fn mount_one(
        src: &str,
        dst: &Path,
        fstype: Option<&str>,
        flags: libc::c_ulong,
        data: Option<&str>,
    ) -> Result<(), NativeError> {
        let src_c = cstr(src)?;
        let dst_c = cpath(dst)?;
        let fs_c = fstype.map(cstr).transpose()?;
        let data_c = data.map(cstr).transpose()?;
        // SAFETY: mount standard avec chaînes NUL-terminées vivantes.
        let rc = unsafe {
            libc::mount(
                src_c.as_ptr(),
                dst_c.as_ptr(),
                fs_c.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
                flags,
                data_c
                    .as_ref()
                    .map_or(std::ptr::null(), |c| c.as_ptr() as *const libc::c_void),
            )
        };
        if rc != 0 {
            return Err(NativeError::Mount(format!(
                "{src} → {} : {}",
                dst.display(),
                std::io::Error::last_os_error()
            )));
        }
        Ok(())
    }

    fn setup_mounts(opts: &NativeOptions) -> Result<Vec<String>, NativeError> {
        let rootfs = opts.rootfs.as_path();
        let mut warnings = Vec::new();
        // Propagation privée obligatoire dans le namespace mount.
        // SAFETY: mount standards.
        let rc = unsafe {
            libc::mount(
                std::ptr::null(),
                cstr("/")?.as_ptr(),
                std::ptr::null(),
                libc::MS_REC | libc::MS_PRIVATE,
                std::ptr::null(),
            )
        };
        if rc != 0 {
            return Err(NativeError::Mount(format!(
                "mount private / : {}",
                std::io::Error::last_os_error()
            )));
        }
        mount_one(
            &rootfs.to_string_lossy(),
            rootfs,
            None,
            libc::MS_BIND | libc::MS_REC,
            None,
        )?;
        for d in ["proc", "sys", "dev", "dev/pts", "dev/shm"] {
            std::fs::create_dir_all(rootfs.join(d))?;
        }
        if let Err(e) = mount_one(
            "proc",
            &rootfs.join("proc"),
            Some("proc"),
            libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
            None,
        ) {
            warnings.push(format!("palier natif : /proc non monté ({e})"));
        }
        if let Err(e) = mount_one(
            "sysfs",
            &rootfs.join("sys"),
            Some("sysfs"),
            libc::MS_RDONLY | libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
            None,
        ) {
            // sysfs ne peut pas être monté depuis un userns sans netns
            // possédé : repli sur un bind du /sys hôte (même vue, non isolée).
            if mount_one(
                "/sys",
                &rootfs.join("sys"),
                None,
                libc::MS_BIND | libc::MS_REC,
                None,
            )
            .is_err()
            {
                warnings.push(format!("palier natif : /sys non monté ({e})"));
            } else {
                warnings.push(
                    "palier natif : /sys lié à l'hôte (sysfs non montable sans netns isolé)"
                        .to_string(),
                );
            }
        }
        let dev = rootfs.join("dev");
        if let Err(e) = mount_one(
            "tmpfs",
            &dev,
            Some("tmpfs"),
            libc::MS_NOSUID | libc::MS_NODEV,
            Some("mode=755,size=65536k"),
        ) {
            warnings.push(format!("palier natif : /dev tmpfs non monté ({e})"));
        } else {
            let _ = std::fs::create_dir_all(dev.join("pts"));
            let _ = std::fs::create_dir_all(dev.join("shm"));
            if let Err(e) = mount_one(
                "devpts",
                &dev.join("pts"),
                Some("devpts"),
                libc::MS_NOSUID | libc::MS_NOEXEC,
                Some("newinstance,ptmxmode=0666,mode=0620"),
            ) {
                warnings.push(format!("palier natif : /dev/pts non monté ({e})"));
            }
            for name in ["null", "zero", "full", "random", "urandom", "tty"] {
                let host = PathBuf::from("/dev").join(name);
                let target = dev.join(name);
                if !host.exists() {
                    continue;
                }
                if !target.exists() {
                    let _ = std::fs::write(&target, b"");
                }
                if let Err(e) =
                    mount_one(&host.to_string_lossy(), &target, None, libc::MS_BIND, None)
                {
                    warnings.push(format!("palier natif : /dev/{name} non lié ({e})"));
                }
            }
            let ptmx = dev.join("ptmx");
            if !ptmx.exists() {
                #[cfg(unix)]
                let _ = std::os::unix::fs::symlink("pts/ptmx", &ptmx);
            }
        }
        // Binds utilisateur (obligatoires : échec explicite).
        for (h, c) in &opts.binds {
            if !c.starts_with('/') {
                return Err(NativeError::Bad(format!(
                    "bind {h}:{c} : chemin conteneur absolu requis"
                )));
            }
            let src = std::fs::canonicalize(h)
                .map_err(|e| NativeError::Mount(format!("bind source {h} : {e}")))?;
            let tgt = rootfs.join(c.trim_start_matches('/'));
            if src.is_dir() {
                std::fs::create_dir_all(&tgt)?;
            } else {
                if let Some(parent) = tgt.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                if !tgt.exists() {
                    std::fs::File::create(&tgt)?;
                }
            }
            mount_one(
                &src.to_string_lossy(),
                &tgt,
                None,
                libc::MS_BIND | libc::MS_REC,
                None,
            )?;
        }
        if opts.readonly_rootfs {
            let root_c = cpath(rootfs)?;
            // SAFETY: remount bind read-only best-effort.
            let rc = unsafe {
                libc::mount(
                    std::ptr::null(),
                    root_c.as_ptr(),
                    std::ptr::null(),
                    libc::MS_BIND | libc::MS_REMOUNT | libc::MS_RDONLY,
                    std::ptr::null(),
                )
            };
            if rc != 0 {
                warnings.push(format!(
                    "palier natif : rootfs readonly non appliqué ({})",
                    std::io::Error::last_os_error()
                ));
            }
        }
        // pivot_root dans le nouveau rootfs.
        // SAFETY: chdir/pivot_root/umount2 standards, chaînes vivantes.
        let dot = cstr(".")?;
        if unsafe { libc::chdir(cpath(rootfs)?.as_ptr()) } != 0 {
            return Err(NativeError::Mount(format!(
                "chdir rootfs : {}",
                std::io::Error::last_os_error()
            )));
        }
        let rc = unsafe { libc::syscall(libc::SYS_pivot_root, dot.as_ptr(), dot.as_ptr()) };
        if rc != 0 {
            return Err(NativeError::Mount(format!(
                "pivot_root : {}",
                std::io::Error::last_os_error()
            )));
        }
        // SAFETY: détache l'ancien root et se place à /.
        unsafe {
            libc::umount2(dot.as_ptr(), libc::MNT_DETACH);
            libc::chdir(cstr("/")?.as_ptr());
        }
        if !opts.hostname.is_empty() {
            let h = cstr(&opts.hostname)?;
            // SAFETY: sethostname dans l'UTS namespace.
            if unsafe { libc::sethostname(h.as_ptr(), opts.hostname.len()) } != 0 {
                warnings.push(format!(
                    "palier natif : hostname non appliqué ({})",
                    std::io::Error::last_os_error()
                ));
            }
        }
        Ok(warnings)
    }

    fn find_in_path(prog: &str, path_env: &str) -> Option<PathBuf> {
        if prog.contains('/') {
            let p = PathBuf::from(prog);
            return p.is_file().then_some(p);
        }
        for dir in path_env.split(':').filter(|d| !d.is_empty()) {
            let p = Path::new(dir).join(prog);
            if p.is_file() {
                return Some(p);
            }
        }
        None
    }

    fn exec_guest(opts: &NativeOptions, workdir: &str) -> ! {
        if let Err(e) = std::env::set_current_dir(workdir) {
            eprintln!("rudocker native : chdir {workdir} : {e}");
            std::process::exit(126);
        }
        let env = base_env(&opts.hostname, &opts.user, &opts.env);
        let path_env = env
            .iter()
            .find(|(k, _)| k == "PATH")
            .map(|(_, v)| v.as_str())
            .unwrap_or("/bin:/usr/bin");
        let Some(prog) = find_in_path(&opts.cmd[0], path_env) else {
            eprintln!("rudocker native : programme introuvable : {}", opts.cmd[0]);
            std::process::exit(127);
        };
        let Ok(prog_c) = cstr(&prog.to_string_lossy()) else {
            std::process::exit(125);
        };
        let mut arg_cs = Vec::with_capacity(opts.cmd.len());
        for a in &opts.cmd {
            match cstr(a) {
                Ok(c) => arg_cs.push(c),
                Err(_) => {
                    eprintln!("rudocker native : argument avec octet nul");
                    std::process::exit(125);
                }
            }
        }
        let mut argv_ptrs: Vec<*const libc::c_char> = arg_cs.iter().map(|c| c.as_ptr()).collect();
        argv_ptrs.push(std::ptr::null());
        let mut env_cs = Vec::with_capacity(env.len());
        for (k, v) in &env {
            match cstr(&format!("{k}={v}")) {
                Ok(c) => env_cs.push(c),
                Err(_) => {
                    eprintln!("rudocker native : variable d'environnement avec octet nul");
                    std::process::exit(125);
                }
            }
        }
        let mut env_ptrs: Vec<*const libc::c_char> = env_cs.iter().map(|c| c.as_ptr()).collect();
        env_ptrs.push(std::ptr::null());
        // SAFETY: execve remplace le processus ; pointeurs valides jusqu'à l'appel.
        unsafe {
            libc::execve(prog_c.as_ptr(), argv_ptrs.as_ptr(), env_ptrs.as_ptr());
        }
        let err = std::io::Error::last_os_error();
        eprintln!("rudocker native : exec {} : {err}", prog.display());
        std::process::exit(if err.raw_os_error() == Some(libc::ENOENT) {
            127
        } else {
            126
        });
    }

    fn write_cgroup(path: &Path, file: &str, val: &str, warnings: &mut Vec<String>) {
        let p = path.join(file);
        if let Err(e) = std::fs::write(&p, val) {
            warnings.push(format!("cgroup {}={val} ignoré : {e}", p.display()));
        }
    }

    fn apply_cgroups(opts: &NativeOptions, pid: u32) -> (Option<PathBuf>, Vec<String>) {
        let mut warnings = Vec::new();
        if !opts.resources.any() {
            return (None, warnings);
        }
        if opts.tier < Tier::UserNsCgroup {
            warnings.push(format!(
                "palier {} : limites CPU/RAM/PIDs ignorées (cgroups non délégués ; watchdog logiciel seulement)",
                opts.tier
            ));
            return (None, warnings);
        }
        let id = if opts.id.is_empty() {
            format!("pid-{pid}")
        } else {
            opts.id.clone()
        };
        let rel = crate::oci::default_cgroup_path(&id);
        let cg = Path::new("/sys/fs/cgroup").join(rel.trim_start_matches('/'));
        if let Err(e) = std::fs::create_dir_all(&cg) {
            warnings.push(format!(
                "palier {} : création cgroup {} impossible ({e}) : limites ignorées",
                opts.tier,
                cg.display()
            ));
            return (None, warnings);
        }
        let r = &opts.resources;
        if let Some(m) = r.memory_limit.filter(|v| *v > 0) {
            write_cgroup(&cg, "memory.max", &m.to_string(), &mut warnings);
        }
        if let Some(swap) = r.memory_swap {
            if swap == -1 {
                write_cgroup(&cg, "memory.swap.max", "max", &mut warnings);
            } else if swap > 0 {
                let mem = r.memory_limit.unwrap_or(0).max(0);
                let swap_only = (swap - mem).max(0);
                write_cgroup(
                    &cg,
                    "memory.swap.max",
                    &swap_only.to_string(),
                    &mut warnings,
                );
            }
        }
        if let Some(q) = r.cpu_quota.filter(|v| *v > 0) {
            let period = r.cpu_period.filter(|v| *v > 0).unwrap_or(100000);
            write_cgroup(&cg, "cpu.max", &format!("{q} {period}"), &mut warnings);
        } else if let Some(s) = r.cpu_shares.filter(|v| *v > 0) {
            let weight = (s / 10).clamp(1, 10000);
            write_cgroup(&cg, "cpu.weight", &weight.to_string(), &mut warnings);
        }
        if let Some(p) = r.pids_limit.filter(|v| *v > 0) {
            write_cgroup(&cg, "pids.max", &p.to_string(), &mut warnings);
        }
        write_cgroup(&cg, "cgroup.procs", &pid.to_string(), &mut warnings);
        (Some(cg), warnings)
    }
}

#[cfg(target_os = "linux")]
use linux::run_sandbox_linux;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_parse() {
        assert_eq!(parse_user_ids(""), (0, 0));
        assert_eq!(parse_user_ids("root"), (0, 0));
        assert_eq!(parse_user_ids("0"), (0, 0));
        assert_eq!(parse_user_ids("1000"), (1000, 1000));
        assert_eq!(parse_user_ids("1000:100"), (1000, 100));
        assert_eq!(parse_user_ids("1000:root"), (1000, 0));
    }

    #[test]
    fn env_filtre_et_workdir() {
        let env = base_env(
            "hote",
            "1000",
            &[("PATH".into(), "/bin".into()), ("FOO".into(), "bar".into())],
        );
        assert!(env.iter().any(|(k, v)| k == "PATH" && v == "/bin"));
        assert!(env
            .iter()
            .any(|(k, v)| k == "RUDOCKER_TIER" && v == "native"));
        assert!(env.iter().any(|(k, v)| k == "HOSTNAME" && v == "hote"));
        assert!(env.iter().any(|(k, v)| k == "FOO" && v == "bar"));
        assert_eq!(safe_workdir(Some("/app/./x")).unwrap(), "/app/x");
        assert!(safe_workdir(Some("/../etc")).is_err());
        assert!(safe_workdir(Some("rel")).is_err());
    }

    #[test]
    fn helper_refuse_palier_bas() {
        let o = NativeOptions {
            tier: Tier::Proot,
            cmd: vec!["/bin/sh".into()],
            ..Default::default()
        };
        assert!(helper_argv(Path::new("/bin/rudocker"), &o).is_err());
    }

    #[test]
    fn helper_ecrit_spec_et_nettoie_chemin() {
        let dir = std::env::temp_dir().join(format!("rudocker-native-t-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("ROOT/bin")).unwrap();
        let mut o = NativeOptions {
            rootfs: dir.join("ROOT"),
            cmd: vec!["/bin/sh".into()],
            tier: Tier::UserNs,
            id: "abc".into(),
            ..Default::default()
        };
        o.env.push(("A".into(), "1".into()));
        let argv = helper_argv(Path::new("/usr/bin/rudocker"), &o).unwrap();
        assert_eq!(argv[1], "__internal-init");
        let spec = PathBuf::from(&argv[2]);
        assert!(spec.is_file());
        let parsed: NativeSpecFile =
            serde_json::from_slice(&std::fs::read(&spec).unwrap()).unwrap();
        assert_eq!(parsed.opts.id, "abc");
        assert_eq!(parsed.opts.cmd, vec!["/bin/sh".to_string()]);
        let _ = std::fs::remove_file(&spec);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
