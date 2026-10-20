//! Backend Bubblewrap Phase 2 (repli userns quand proot absent).
//! Requiert : userns actifs + bwrap dans PATH.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum BwrapError {
    #[error("bwrap introuvable dans PATH ou userns inactifs")]
    NotAvailable,
    #[error("io: {0}")]
    Io(String),
    #[error("le processus bwrap a échoué: {0}")]
    Run(String),
}

impl From<std::io::Error> for BwrapError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e.to_string())
    }
}

#[derive(Debug, Clone, Default)]
pub struct BwrapOptions {
    pub binds: Vec<(String, String)>,
    pub workdir: Option<String>,
    pub env: Vec<(String, String)>,
}

pub fn find_bwrap() -> Option<std::path::PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths).find_map(|dir| {
            let p = dir.join("bwrap");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(md) = std::fs::metadata(&p) {
                    if md.permissions().mode() & 0o111 != 0 {
                        return Some(p);
                    }
                }
                None
            }
            #[cfg(not(unix))]
            {
                if p.is_file() {
                    return Some(p);
                }
                None
            }
        })
    })
}

pub fn userns_enabled() -> bool {
    std::fs::read_to_string("/proc/sys/user/max_user_namespaces")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|v| v > 0)
        .unwrap_or(false)
}

pub fn build_argv(
    bwrap_bin: &std::path::Path,
    rootfs: &std::path::Path,
    opts: &BwrapOptions,
    cmd: &[String],
) -> Vec<String> {
    let mut argv = vec![bwrap_bin.to_string_lossy().to_string()];
    argv.push("--die-with-parent".to_string());
    argv.push("--bind".to_string());
    argv.push(rootfs.to_string_lossy().to_string());
    argv.push("/".to_string());
    argv.push("--proc".to_string());
    argv.push("/proc".to_string());
    argv.push("--dev".to_string());
    argv.push("/dev".to_string());
    for (h, c) in &opts.binds {
        argv.push("--bind".to_string());
        argv.push(h.clone());
        argv.push(c.clone());
    }
    if let Some(w) = &opts.workdir {
        argv.push("--chdir".to_string());
        argv.push(w.clone());
    }
    argv.push("--".to_string());
    argv.extend(cmd.iter().cloned());
    argv
}

pub async fn run(
    rootfs: &std::path::Path,
    opts: &BwrapOptions,
    cmd: &[String],
) -> Result<i32, BwrapError> {
    if !userns_enabled() {
        return Err(BwrapError::NotAvailable);
    }
    let bin = find_bwrap().ok_or(BwrapError::NotAvailable)?;
    let argv = build_argv(&bin, rootfs, opts, cmd);
    let mut command = tokio::process::Command::new(&argv[0]);
    command.args(&argv[1..]);
    // bwrap purge l'env par défaut ? Non : on ajoute explicitement.
    for (k, v) in &opts.env {
        command.env(k, v);
    }
    let status = command
        .status()
        .await
        .map_err(|e| BwrapError::Run(format!("spawn {} : {e}", argv[0])))?;
    Ok(status.code().unwrap_or(127))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn argv_binds_root() {
        let opts = BwrapOptions {
            binds: vec![("/tmp".into(), "/tmp".into())],
            workdir: Some("/app".into()),
            env: vec![],
        };
        let argv = build_argv(
            std::path::Path::new("/usr/bin/bwrap"),
            std::path::Path::new("/rootfs"),
            &opts,
            &["sh".to_string()],
        );
        assert!(argv.contains(&"--bind".to_string()));
        assert!(argv.contains(&"/".to_string()));
        assert_eq!(argv.last().map(String::as_str), Some("sh"));
    }
}
