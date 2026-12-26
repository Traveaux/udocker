//! Utilitaires de processus partagés par les helpers natifs/directs :
//! relais des signaux vers l'invité et attente de sortie.
//!
//! Appelé uniquement depuis les helpers `__internal-init` / `__direct-exec`,
//! avant la création du runtime tokio (processus mono-thread, `fork` sûr).

use std::sync::atomic::{AtomicI32, Ordering};

static PENDING: AtomicI32 = AtomicI32::new(0);

#[cfg(unix)]
extern "C" fn on_signal(sig: libc::c_int) {
    // Handler async-signal-safe : stocke le signal dans un atomique.
    PENDING.store(sig, Ordering::SeqCst);
}

/// Installe TERM/INT/HUP/QUIT → mémorisés pour relais.
pub fn install_handlers() {
    #[cfg(unix)]
    for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGQUIT] {
        // SAFETY: handler async-signal-safe (store atomique uniquement).
        unsafe {
            libc::signal(sig, on_signal as *const () as libc::sighandler_t);
        }
    }
}

/// Attend `child` en relayant les signaux reçus (TERM/INT/HUP/QUIT).
/// Retourne le code de sortie (128+signal si tué par signal, 125 si wait échoue).
#[cfg(unix)]
pub fn wait_forward(child: libc::pid_t) -> i32 {
    loop {
        let sig = PENDING.swap(0, Ordering::SeqCst);
        if sig != 0 {
            // SAFETY: kill sur un PID enfant valide.
            unsafe {
                libc::kill(child, sig);
            }
        }
        let mut status: libc::c_int = 0;
        // SAFETY: waitpid standard sur notre enfant.
        let r = unsafe { libc::waitpid(child, &mut status, 0) };
        if r == -1 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return 125;
        }
        if libc::WIFEXITED(status) {
            return libc::WEXITSTATUS(status);
        }
        if libc::WIFSIGNALED(status) {
            return 128 + libc::WTERMSIG(status);
        }
    }
}

#[cfg(not(unix))]
pub fn wait_forward(_child: i32) -> i32 {
    125
}

/// Transforme un code `ExitStatus` (tokio/std) en code de sortie shell.
pub fn exit_code(status: std::process::ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status.signal().map(|s| 128 + s).unwrap_or(128)
    }
    #[cfg(not(unix))]
    {
        128
    }
}
