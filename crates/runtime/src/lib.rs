//! rudocker-runtime : backends d'exécution + détection hôte (doctor).
//! Choix auto : Proot préféré (demande utilisateur), sinon meilleur backend userns dispo.
//! Fonctionne même avec très peu de permissions (dégradé expliqué par doctor).

pub mod backend;
pub mod bwrap;
pub mod detect;
pub mod oci;
pub mod proot;

pub use backend::{BackendKind, ExecutionBackend};
pub use detect::{detect_environment, pick_backend, BinaryStatus, EnvReport};
