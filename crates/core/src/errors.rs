use thiserror::Error;

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("référence image invalide '{0}': {1}")]
    BadReference(String, String),
    #[error("réseau: {0}")]
    Http(String),
    #[error("auth registry: {0}")]
    Auth(String),
    #[error("manifest introuvable pour {0} / {1}")]
    ManifestNotFound(String, String),
    #[error("digest inattendu: attendu {expected}, calculé {got}")]
    DigestMismatch { expected: String, got: String },
    #[error("io: {0}")]
    Io(String),
    #[error("json: {0}")]
    Json(String),
}

impl From<reqwest::Error> for CoreError {
    fn from(e: reqwest::Error) -> Self {
        Self::Http(e.to_string())
    }
}

impl From<std::io::Error> for CoreError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e.to_string())
    }
}

impl From<serde_json::Error> for CoreError {
    fn from(e: serde_json::Error) -> Self {
        Self::Json(e.to_string())
    }
}
