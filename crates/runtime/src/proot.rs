//! Backend PRoot Phase 2 : exécution sans namespaces.
//! Binaire : ~/.rudocker/bin/proot (embarqué via `setup --install-proot`) sinon PATH.
//! Flags : -R rootfs, -b host:cont, -w workdir, -0 (émulation root), --kill-on-exit.

use crate::backend::BackendKind;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ProotError {
    #[error("proot introuvable (ni ~/.rudocker/bin/proot ni PATH) : lancez `rudocker setup --install-proot`")]
    NotFound,
    #[error("io: {0}")]
    Io(String),
    #[error("téléchargement englib: {0}")]
    Download(String),
    #[error("le processus proot a échoué: {0}")]
    Run(String),
}

impl From<std::io::Error> for ProotError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e.to_string())
    }
}

/// Tarball udocker-englib (même source que udocker 1.3.17, Apache-2.0).
pub const ENGLIB_URL: &str = "https://download.a.incd.pt/udocker/udocker-englib-1.2.11.tar.gz";

pub fn embedded_path(root: &std::path::Path) -> std::path::PathBuf {
    root.join("bin").join("proot")
}

/// Localise le binaire proot (embarqué d'abord, comme udocker UDOCKER).
pub fn find_proot(root: &std::path::Path) -> Option<std::path::PathBuf> {
    let emb = embedded_path(root);
    if emb.is_file() {
        return Some(emb);
    }
    which("proot").map(std::path::PathBuf::from)
}

fn which(name: &str) -> Option<String> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths).find_map(|dir| {
            let p = dir.join(name);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(md) = std::fs::metadata(&p) {
                    if md.permissions().mode() & 0o111 != 0 {
                        return Some(p.to_string_lossy().to_string());
                    }
                }
                None
            }
            #[cfg(not(unix))]
            {
                if p.is_file() {
                    return Some(p.to_string_lossy().to_string());
                }
                None
            }
        })
    })
}

/// Cherche le proot vivant qui utilise `rootfs` comme racine (`-r`).
/// Permet à `rudocker ps` de refléter l'état réel des conteneurs lancés
/// par nohup (la base SQLite ne suit pas les processus externes).
pub fn pid_for_rootfs(rootfs: &std::path::Path) -> Option<u32> {
    pids_for_rootfs(rootfs).into_iter().next()
}

/// Tous les proot vivants qui utilisent `rootfs` comme racine (`-r`).
pub fn pids_for_rootfs(rootfs: &std::path::Path) -> Vec<u32> {
    let wanted = rootfs.to_string_lossy();
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return out;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(cmdline) = std::fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        if cmdline_uses_rootfs(&cmdline, &wanted) {
            // Un zombie (invité mort, parent non récolteur) n'est plus actif.
            if is_zombie(&entry.path()) {
                continue;
            }
            if let Ok(pid) = name.parse::<u32>() {
                out.push(pid);
            }
        }
    }
    out.sort_unstable();
    out
}

/// Vrai si le processus est un zombie (état Z).
fn is_zombie(proc_dir: &std::path::Path) -> bool {
    let Ok(stat) = std::fs::read_to_string(proc_dir.join("stat")) else {
        return false;
    };
    stat.rsplit_once(") ")
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .map(|s| s == "Z")
        .unwrap_or(false)
}

/// Processus enfants directs de `pid` (le processus invité sous proot).
pub fn child_pids(pid: u32) -> Vec<u32> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return out;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        // /proc/<pid>/stat : « pid (comm) state ppid … ». Après le nom
        // entre parenthèses, le 1er champ est l'état, le 2e le ppid.
        if let Some(ppid) = stat
            .rsplit_once(") ")
            .and_then(|(_, rest)| rest.split_whitespace().nth(1))
            .and_then(|v| v.parse::<u32>().ok())
        {
            if ppid == pid {
                if let Ok(p) = name.parse::<u32>() {
                    out.push(p);
                }
            }
        }
    }
    out.sort_unstable();
    out
}

/// Nombre de descripteurs ouverts par `pid` (0 si le processus a disparu).
pub fn open_fds(pid: u32) -> u64 {
    std::fs::read_dir(format!("/proc/{pid}/fd"))
        .map(|entries| entries.flatten().count() as u64)
        .unwrap_or(0)
}

/// Nombre de descripteurs ouverts par un processus **et tous ses descendants**.
///
/// Signal de santé : un client qui fuit ses descripteurs (sockets jamais
/// fermées) reste vivant mais cesse de faire son travail. Sur Android, le
/// processus ne voit que ses propres descendants (`/proc/<pid>/fd`).
pub fn fd_count_tree(pid: u32) -> u64 {
    let mut seen: Vec<u32> = Vec::new();
    let mut stack = vec![pid];
    let mut total = 0u64;
    while let Some(p) = stack.pop() {
        if seen.contains(&p) {
            continue;
        }
        seen.push(p);
        total += open_fds(p);
        stack.extend(child_pids(p));
    }
    total
}

/// Envoie un signal à un PID. Retourne false si le processus n'existe plus.
pub fn signal_pid(pid: u32, signal: i32) -> bool {
    #[cfg(unix)]
    {
        // SAFETY: kill() avec un pid et un signal valides.
        unsafe { libc::kill(pid as libc::pid_t, signal) == 0 }
    }
    #[cfg(not(unix))]
    {
        let _ = (pid, signal);
        false
    }
}

/// Signal TERM (15) : arrêt gracieux.
pub const SIGTERM: i32 = 15;
/// Signal KILL (9) : arrêt immédiat.
pub const SIGKILL: i32 = 9;

/// Vrai si le processus existe encore.
pub fn pid_alive(pid: u32) -> bool {
    std::path::Path::new(&format!("/proc/{pid}")).exists()
}

/// Vrai si la ligne de commande est celle d'un proot dont `-r` vaut rootfs.
fn cmdline_uses_rootfs(cmdline: &[u8], wanted_root: &str) -> bool {
    let args: Vec<&[u8]> = cmdline.split(|b| *b == 0).collect();
    let is_proot = args.first().map(|a| a.ends_with(b"proot")).unwrap_or(false);
    if !is_proot {
        return false;
    }
    args.windows(2).any(|w| {
        (w[0] == b"-r" && w[1] == wanted_root.as_bytes())
            || w[0] == format!("-r={wanted_root}").as_bytes()
    })
}

#[derive(Debug, Clone, Default)]
pub struct ProotOptions {
    /// Binds host:cont (le conteneur est déjà -R rootfs ; /proc /sys /dev ajoutés par défaut).
    pub binds: Vec<(String, String)>,
    pub workdir: Option<String>,
    /// Émulation root (proot -0), pour `--user root` / installs type yum.
    pub emulate_root: bool,
    /// Variables d'env supplémentaires dans le conteneur.
    pub env: Vec<(String, String)>,
}

/// Construit l'argv proot (testable sans exécuter).
/// Style udocker : `-r rootfs`, pas de séparateur `--`
/// (les vieux proot embarqués rejettent `--`).
pub fn build_argv(
    proot_bin: &std::path::Path,
    rootfs: &std::path::Path,
    opts: &ProotOptions,
    cmd: &[String],
) -> Vec<String> {
    let termux = rudocker_core::net::is_termux();
    let mut argv = vec![proot_bin.to_string_lossy().to_string()];
    argv.push("--kill-on-exit".to_string());
    if termux {
        // Indispensable sur Android : hardlinks limités + IPC SysV (Java).
        argv.push("--link2symlink".to_string());
        argv.push("--sysvipc".to_string());
        if let Some(release) = kernel_release() {
            argv.push("-k".to_string());
            argv.push(release);
        }
    }
    // Image d'une autre architecture (ex. traffmonetizer amd64 sur Termux
    // arm64) : proot doit passer par qemu-user, comme udocker.
    if let Some(qemu) = qemu_for_guest(rootfs, cmd.first().map(String::as_str)) {
        argv.push("-q".to_string());
        argv.push(qemu);
    }
    if opts.emulate_root {
        argv.push("-0".to_string());
    }
    argv.push("-r".to_string());
    argv.push(rootfs.to_string_lossy().to_string());
    // Binds système minimaux (comme udocker) : /proc /sys /dev du host.
    for (h, c) in [("/proc", "/proc"), ("/sys", "/sys"), ("/dev", "/dev")] {
        if std::path::Path::new(h).exists() {
            argv.push("-b".to_string());
            argv.push(format!("{h}:{c}"));
        }
    }
    let mut binds = opts.binds.clone();
    if termux {
        // Le rootfs de l'image n'a pas le resolv.conf d'Android.
        if let Some(prefix) = std::env::var_os("PREFIX") {
            let resolv = std::path::PathBuf::from(prefix).join("etc/resolv.conf");
            if resolv.is_file()
                && !binds
                    .iter()
                    .any(|(_, c)| c == "/etc/resolv.conf" || c == "/etc/resolv.conf!")
            {
                binds.push((
                    resolv.to_string_lossy().to_string(),
                    "/etc/resolv.conf".to_string(),
                ));
            }
        }
    }
    for (h, c) in &binds {
        argv.push("-b".to_string());
        argv.push(format!("{h}:{c}"));
    }
    argv.push("-w".to_string());
    argv.push(opts.workdir.clone().unwrap_or_else(|| "/".to_string()));
    argv.extend(cmd.iter().cloned());
    argv
}

/// Version noyau vue par les binaires invités (Android refuse souvent
/// `/proc/sys/kernel/osrelease`, `uname -r` reste lisible).
fn kernel_release() -> Option<String> {
    std::process::Command::new("uname")
        .arg("-r")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Lit `e_machine` d'un en-tête ELF (indépendant 32/64 bits).
fn elf_machine(path: &std::path::Path) -> Option<u16> {
    use std::io::Read;
    let mut head = [0u8; 20];
    std::fs::File::open(path).ok()?.read_exact(&mut head).ok()?;
    if &head[0..4] != b"\x7fELF" {
        return None;
    }
    Some(match head[5] {
        1 => u16::from_le_bytes([head[18], head[19]]),
        2 => u16::from_be_bytes([head[18], head[19]]),
        _ => return None,
    })
}

/// Résout un chemin dans le rootfs en suivant les liens (les cibles absolues
/// doivent rester dans le rootfs, pas sur l'hôte).
fn resolve_in_rootfs(
    rootfs: &std::path::Path,
    mut path: std::path::PathBuf,
) -> Option<std::path::PathBuf> {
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

/// Localise le programme dans le rootfs (chemin absolu ou PATH standard).
fn find_guest_program(rootfs: &std::path::Path, prog: &str) -> Option<std::path::PathBuf> {
    let mut candidates = Vec::new();
    if prog.contains('/') {
        candidates.push(rootfs.join(prog.trim_start_matches('/')));
    } else {
        for dir in ["bin", "usr/bin", "usr/local/bin", "sbin", "usr/sbin"] {
            candidates.push(rootfs.join(dir).join(prog));
        }
    }
    candidates
        .into_iter()
        .find_map(|p| resolve_in_rootfs(rootfs, p).filter(|p| p.is_file()))
}

fn guest_arch(rootfs: &std::path::Path, prog: &str) -> Option<&'static str> {
    let path = find_guest_program(rootfs, prog)?;
    match elf_machine(&path)? {
        0x03 => Some("i386"),
        0x28 => Some("arm"),
        0x3e => Some("x86_64"),
        0xb7 => Some("aarch64"),
        0xf3 => Some("riscv64"),
        _ => None,
    }
}

fn host_qemu_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86" => "i386",
        other => other,
    }
}

fn is_executable(path: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .map(|m| m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// qemu-user à utiliser si le binaire invité n'a pas l'architecture hôte.
/// Termux fournit `$PREFIX/bin/qemu-<arch>` (paquet qemu-user).
fn qemu_for_guest(rootfs: &std::path::Path, prog: Option<&str>) -> Option<String> {
    let guest = guest_arch(rootfs, prog?)?;
    if guest == host_qemu_arch() {
        return None;
    }
    let name = format!("qemu-{guest}");
    if let Some(prefix) = std::env::var_os("PREFIX") {
        let p = std::path::PathBuf::from(prefix).join("bin").join(&name);
        if is_executable(&p) {
            return Some(p.to_string_lossy().to_string());
        }
    }
    which(&name)
}

/// Exécute cmd dans rootfs via proot (hérite stdout/stderr, env ajouté).
/// Retourne le code de sortie.
pub async fn run(
    root: &std::path::Path,
    rootfs: &std::path::Path,
    opts: &ProotOptions,
    cmd: &[String],
) -> Result<i32, ProotError> {
    let bin = find_proot(root).ok_or(ProotError::NotFound)?;
    let argv = build_argv(&bin, rootfs, opts, cmd);
    let mut command = tokio::process::Command::new(&argv[0]);
    command.args(&argv[1..]);
    // Termux injecte `LD_PRELOAD=libtermux-exec-ld-preload.so` dans les
    // shells interactifs. Ce preload réécrit les chemins passés à
    // execve/access (`/bin/echo` -> `$PREFIX/bin/echo`), ce qui casse le
    // loader interne de proot (ENOENT sur les binaires ELF dynamiques).
    // udocker ne transmet que TERM/PATH/PROOT_TMP_DIR au processus proot.
    command.env_remove("LD_PRELOAD");
    command.env_remove("LD_LIBRARY_PATH");
    command.env_remove("LD_AUDIT");
    for (k, v) in &opts.env {
        command.env(k, v);
    }
    let status = command
        .status()
        .await
        .map_err(|e| ProotError::Run(format!("spawn {} : {e}", argv[0])))?;
    Ok(status.code().unwrap_or(127))
}

/// Installe le proot embarqué depuis le tarball englib (46 Mo, une fois).
/// Extrait uniquement `udocker_dir/bin/proot-<arch>` vers `<root>/bin/proot`.
/// `on_status` reçoit des messages humains (ou JSON côté CLI).
pub async fn install_embedded<F>(
    root: &std::path::Path,
    mut on_status: F,
) -> Result<std::path::PathBuf, ProotError>
where
    F: FnMut(&str),
{
    let arch = std::env::consts::ARCH;
    let wanted = match arch {
        "x86_64" => "udocker_dir/bin/proot-x86_64",
        "aarch64" => "udocker_dir/bin/proot-arm64",
        "x86" => "udocker_dir/bin/proot-x86",
        "arm" => "udocker_dir/bin/proot-arm",
        other => {
            return Err(ProotError::Download(format!(
                "arch {other} non couverte par englib (x86_64/aarch64/x86/arm)"
            )));
        }
    };
    let url = std::env::var("UDOCKER_TARBALL").unwrap_or_else(|_| ENGLIB_URL.to_string());
    on_status(&format!("téléchargement {url} (46 Mo, une fois)…"));
    let client = rudocker_core::net::client_builder()
        .user_agent("rudocker/0.1.0 setup")
        .build()
        .map_err(|e| ProotError::Download(e.to_string()))?;
    let bytes = client
        .get(&url)
        .send()
        .await
        .map_err(|e| ProotError::Download(e.to_string()))?
        .error_for_status()
        .map_err(|e| ProotError::Download(e.to_string()))?
        .bytes()
        .await
        .map_err(|e| ProotError::Download(e.to_string()))?;
    on_status("extraction du binaire proot…");
    let gz = flate2::read::GzDecoder::new(&bytes[..]);
    let mut archive = tar::Archive::new(gz);
    let dest = embedded_path(root);
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut found = false;
    for entry in archive
        .entries()
        .map_err(|e| ProotError::Download(e.to_string()))?
    {
        let mut entry = entry.map_err(|e| ProotError::Download(e.to_string()))?;
        let path = entry
            .path()
            .map_err(|e| ProotError::Download(e.to_string()))?;
        if path.to_string_lossy() == wanted {
            entry
                .unpack(&dest)
                .map_err(|e| ProotError::Download(e.to_string()))?;
            found = true;
            break;
        }
    }
    if !found {
        return Err(ProotError::Download(format!("{wanted} absent du tarball")));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&dest)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&dest, perms)?;
    }
    on_status(&format!("proot installé : {}", dest.display()));
    Ok(dest)
}

pub struct ProotBackend {
    pub binary: std::path::PathBuf,
}

impl ProotBackend {
    pub fn discover(root: &std::path::Path) -> Option<Self> {
        find_proot(root).map(|binary| Self { binary })
    }
    pub fn kind(&self) -> BackendKind {
        BackendKind::Proot
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trouve_les_enfants_directs() {
        // Un enfant réel doit apparaître dans la liste des enfants.
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep");
        let pid = child.id();
        let children = child_pids(std::process::id());
        assert!(
            children.contains(&pid),
            "l'enfant {pid} est absent de {children:?}"
        );
        // Un PID sans enfant ne renvoie rien.
        assert!(child_pids(u32::MAX).is_empty());
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn compte_les_descripteurs_du_processus_et_de_ses_enfants() {
        let pid = std::process::id();
        let own = open_fds(pid);
        assert!(own > 0, "le processus courant a au moins un descripteur");
        // L'arbre contient au moins les descripteurs du processus lui-même.
        assert!(fd_count_tree(pid) >= own);
        // Un PID inexistant ne compte rien (pas de panique).
        assert_eq!(fd_count_tree(u32::MAX), 0);
    }

    #[test]
    fn argv_contains_r_binds_workdir() {
        let opts = ProotOptions {
            binds: vec![("/tmp".into(), "/tmp".into())],
            workdir: Some("/app".into()),
            emulate_root: true,
            env: vec![],
        };
        let argv = build_argv(
            std::path::Path::new("/bin/proot"),
            std::path::Path::new("/rootfs"),
            &opts,
            &["echo".to_string(), "hi".to_string()],
        );
        assert!(argv.contains(&"-r".to_string()));
        assert!(argv.contains(&"-0".to_string()));
        assert!(argv.contains(&"-w".to_string()));
        assert_eq!(argv.last().map(String::as_str), Some("hi"));
    }

    #[test]
    fn detecte_arch_du_binaire_invite() {
        let base = std::env::temp_dir().join(format!("rudocker-elf-{}", std::process::id()));
        let bin = base.join("usr/local/bin");
        std::fs::create_dir_all(&bin).unwrap();
        let mut elf = [0u8; 20];
        elf[0..4].copy_from_slice(b"\x7fELF");
        elf[4] = 2; // 64 bits
        elf[5] = 1; // little endian
                    // e_machine = 0x3e (x86_64)
        elf[18] = 0x3e;
        std::fs::write(bin.join("cli"), elf).unwrap();
        assert_eq!(guest_arch(&base, "/usr/local/bin/cli"), Some("x86_64"));
        assert_eq!(guest_arch(&base, "cli"), Some("x86_64"));
        // b7 = aarch64
        let mut arm = elf;
        arm[18] = 0xb7;
        std::fs::write(bin.join("armbin"), arm).unwrap();
        assert_eq!(guest_arch(&base, "armbin"), Some("aarch64"));
        // Script sans en-tête ELF : pas de détection.
        std::fs::write(bin.join("script"), b"#!/bin/sh\necho hi\n").unwrap();
        assert_eq!(guest_arch(&base, "script"), None);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn detecte_rootfs_depuis_cmdline() {
        let cmd = b"/data/data/com.termux/files/usr/bin/proot\0--kill-on-exit\0-r\0/home/u/.rudocker/containers/abc/ROOT\0-w\0/\0/bin/sh\0";
        assert!(cmdline_uses_rootfs(
            cmd,
            "/home/u/.rudocker/containers/abc/ROOT"
        ));
        assert!(!cmdline_uses_rootfs(
            cmd,
            "/home/u/.rudocker/containers/xyz/ROOT"
        ));
        // Un autre binaire n'est pas un proot.
        let other = b"bash\0-r\0/home/u/.rudocker/containers/abc/ROOT\0";
        assert!(!cmdline_uses_rootfs(
            other,
            "/home/u/.rudocker/containers/abc/ROOT"
        ));
    }
}
