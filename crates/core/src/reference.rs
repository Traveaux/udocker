//! Parsing de références image : [registry/]repo/image[:tag][@digest].
//! Compatible avec les formes acceptées par udocker pull.

use crate::errors::CoreError;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Platform {
    pub os: String,
    pub architecture: String,
}

impl Default for Platform {
    fn default() -> Self {
        Self {
            os: "linux".to_string(),
            architecture: "amd64".to_string(),
        }
    }
}

impl std::str::FromStr for Platform {
    type Err = CoreError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut parts = s.splitn(2, '/');
        let os = parts.next().unwrap_or("linux");
        let arch = parts
            .next()
            .ok_or_else(|| CoreError::BadReference(s.into(), "format attendu os/arch".into()))?;
        if os.is_empty() || arch.is_empty() {
            return Err(CoreError::BadReference(
                s.into(),
                "os et arch non vides requis".into(),
            ));
        }
        Ok(Self {
            os: os.to_string(),
            architecture: normalize_arch(arch),
        })
    }
}

/// Normalise les alias d'arch (arm64/aarch64, x86_64/amd64…).
pub fn normalize_arch(a: &str) -> String {
    match a {
        "x86_64" | "amd64" => "amd64".to_string(),
        "aarch64" | "arm64" => "arm64".to_string(),
        "armv7l" | "arm" => "arm".to_string(),
        other => other.to_string(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageRef {
    /// Hôte registry, ex registry-1.docker.io
    pub registry: String,
    /// Chemin repo, ex library/busybox
    pub repository: String,
    /// Tag, défaut latest
    pub tag: String,
    /// Digest piné éventuel (sha256:…)
    pub digest: Option<String>,
}

impl ImageRef {
    pub fn parse(s: &str) -> Result<Self, CoreError> {
        let s = s.trim();
        if s.is_empty() {
            return Err(CoreError::BadReference(s.into(), "référence vide".into()));
        }
        // Sépare un éventuel @digest
        let (before_digest, digest) = match s.split_once('@') {
            Some((b, d)) => {
                if !d.starts_with("sha256:") || d.len() != 7 + 64 {
                    return Err(CoreError::BadReference(
                        s.into(),
                        "digest attendu sha256:<64hex>".into(),
                    ));
                }
                (b, Some(d.to_string()))
            }
            None => (s, None),
        };
        // Sépare un éventuel :tag (après le dernier /, pour ne pas couper le port du registry)
        let (registry_and_repo, tag) = match before_digest.rsplit_once('/') {
            Some((head, tail)) => match tail.split_once(':') {
                Some((repo_tail, tag)) => {
                    if tag.is_empty() {
                        return Err(CoreError::BadReference(
                            s.into(),
                            "tag vide après ':'".into(),
                        ));
                    }
                    (format!("{head}/{repo_tail}"), tag.to_string())
                }
                None => (before_digest.to_string(), "latest".to_string()),
            },
            None => match before_digest.split_once(':') {
                Some((repo, tag)) => (repo.to_string(), tag.to_string()),
                None => (before_digest.to_string(), "latest".to_string()),
            },
        };
        // Registry = premier composant contenant '.' ou ':' ou == localhost
        let (registry, repository) = match registry_and_repo.split_once('/') {
            Some((first, rest)) => {
                if first.contains('.') || first.contains(':') || first == "localhost" {
                    (first.to_string(), rest.to_string())
                } else {
                    (docker_hub_registry().to_string(), registry_and_repo.clone())
                }
            }
            None => (docker_hub_registry().to_string(), registry_and_repo.clone()),
        };
        if repository.is_empty() {
            return Err(CoreError::BadReference(s.into(), "repository vide".into()));
        }
        // Docker Hub : préfixe library/ si nom simple (comme udocker/docker).
        let repository = if registry == docker_hub_registry() && !repository.contains('/') {
            format!("library/{repository}")
        } else {
            repository
        };
        Ok(Self {
            registry,
            repository,
            tag,
            digest,
        })
    }

    /// Référence canonique repo:tag (sans registry pour l'affichage court si Docker Hub).
    pub fn short(&self) -> String {
        let repo = self
            .repository
            .strip_prefix("library/")
            .unwrap_or(&self.repository);
        format!("{repo}:{}", self.tag)
    }
}

impl std::fmt::Display for ImageRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}:{}", self.registry, self.repository, self.tag)
    }
}

pub fn docker_hub_registry() -> &'static str {
    "registry-1.docker.io"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_simple_defaults_to_hub_library_latest() {
        let r = ImageRef::parse("busybox").unwrap();
        assert_eq!(r.registry, "registry-1.docker.io");
        assert_eq!(r.repository, "library/busybox");
        assert_eq!(r.tag, "latest");
    }

    #[test]
    fn parse_with_tag_and_org() {
        let r = ImageRef::parse("fedora:39").unwrap();
        assert_eq!(r.repository, "library/fedora");
        assert_eq!(r.tag, "39");
        let r = ImageRef::parse("iscampos/openqcd").unwrap();
        assert_eq!(r.repository, "iscampos/openqcd");
    }

    #[test]
    fn parse_custom_registry_keeps_path() {
        let r = ImageRef::parse("quay.io/biocontainers/scikit-bio:0.2.3").unwrap();
        assert_eq!(r.registry, "quay.io");
        assert_eq!(r.repository, "biocontainers/scikit-bio");
        assert_eq!(r.tag, "0.2.3");
    }

    #[test]
    fn parse_platform() {
        let p: Platform = "linux/arm64".parse().unwrap();
        assert_eq!(p.architecture, "arm64");
        let p: Platform = "linux/aarch64".parse().unwrap();
        assert_eq!(p.architecture, "arm64");
    }
}
