//! Client registry OCI/Docker v2 minimal (Phase 1).
//! Supporte : Bearer realm/service/scope, manifest list multi-arch,
//! sélection par platform, téléchargement blob avec progression + vérif sha256.
//! Point de vérité formats : udocker/docker.py côté Python, spec OCI.

use crate::errors::CoreError;
use crate::reference::{ImageRef, Platform};
use futures_util::StreamExt;
use serde::Deserialize;
use sha2::Digest;

const MANIFEST_LIST: &str = "application/vnd.docker.distribution.manifest.list.v2+json";
const MANIFEST_V2: &str = "application/vnd.docker.distribution.manifest.v2+json";
const MANIFEST_OCI_INDEX: &str = "application/vnd.oci.image.index.v1+json";
const MANIFEST_OCI: &str = "application/vnd.oci.image.manifest.v1+json";

#[derive(Debug, Clone)]
pub enum ProgressEvent {
    BlobStart {
        digest: String,
        size: Option<u64>,
    },
    BlobChunk {
        digest: String,
        downloaded: u64,
        total: Option<u64>,
    },
    BlobDone {
        digest: String,
        path: std::path::PathBuf,
    },
    Status(String),
}

#[derive(Debug, Clone)]
pub struct RegistryClient {
    inner: reqwest::Client,
    pub platform: Platform,
}

impl RegistryClient {
    pub fn new(platform: Platform) -> Result<Self, CoreError> {
        let inner = crate::net::client_builder()
            .build()
            .map_err(CoreError::from)?;
        Ok(Self { inner, platform })
    }

    fn base(&self, image: &ImageRef) -> String {
        format!("https://{}/v2/{}", image.registry, image.repository)
    }

    /// Récupère un token Bearer en suivant le challenge WWW-Authenticate.
    /// Retourne None si le registry accepte l'anonyme (pas de 401).
    async fn bearer_token(
        &self,
        image: &ImageRef,
        auth_header: &str,
    ) -> Result<Option<String>, CoreError> {
        let params = parse_www_authenticate(auth_header)
            .ok_or_else(|| CoreError::Auth(format!("WWW-Authenticate illisible: {auth_header}")))?;
        let realm = params.get("realm").cloned().unwrap_or_default();
        let service = params.get("service").cloned().unwrap_or_default();
        let scope = params
            .get("scope")
            .cloned()
            .unwrap_or_else(|| format!("repository:{}:pull", image.repository));
        let mut url =
            url::Url::parse(&realm).map_err(|e| CoreError::Auth(format!("realm invalide: {e}")))?;
        url.query_pairs_mut()
            .append_pair("service", &service)
            .append_pair("scope", &scope);
        let resp = self.inner.get(url).send().await?;
        if !resp.status().is_success() {
            return Err(CoreError::Auth(format!(
                "token endpoint HTTP {}",
                resp.status()
            )));
        }
        #[derive(Deserialize)]
        struct TokenResp {
            token: Option<String>,
            #[serde(rename = "access_token")]
            access_token: Option<String>,
        }
        let body: TokenResp = resp.json().await?;
        Ok(body.token.or(body.access_token))
    }

    async fn get_manifest_body(
        &self,
        image: &ImageRef,
        reference: &str,
        token: Option<&str>,
    ) -> Result<(reqwest::StatusCode, Option<String>, Vec<u8>, Option<String>), CoreError> {
        let url = format!("{}/manifests/{reference}", self.base(image));
        let mut req = self.inner.get(&url).header(
            "Accept",
            format!("{MANIFEST_LIST}, {MANIFEST_OCI_INDEX}, {MANIFEST_V2}, {MANIFEST_OCI}"),
        );
        if let Some(t) = token {
            req = req.bearer_auth(t);
        }
        let resp = req.send().await?;
        let status = resp.status();
        let www_auth = resp
            .headers()
            .get("www-authenticate")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let digest = resp
            .headers()
            .get("docker-content-digest")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let bytes = resp.bytes().await.map_err(CoreError::from)?.to_vec();
        Ok((status, www_auth, bytes, digest))
    }

    /// Télécharge le manifest final (suit manifest list → choix platform).
    /// Retourne (manifest_json, digest_manifest, config_digest, layers Bilder).
    pub async fn fetch_resolved_manifest(
        &self,
        image: &ImageRef,
    ) -> Result<ResolvedManifest, CoreError> {
        let reference = image.digest.clone().unwrap_or_else(|| image.tag.clone());
        // Tentative 1 : anonyme, puis Bearer si 401.
        let (status, www_auth, body, digest) =
            self.get_manifest_body(image, &reference, None).await?;
        let (body, digest) = if status == reqwest::StatusCode::UNAUTHORIZED {
            let header = www_auth.unwrap_or_default();
            let token = self.bearer_token(image, &header).await?;
            let (s2, _, b2, d2) = self
                .get_manifest_body(image, &reference, token.as_deref())
                .await?;
            if !s2.is_success() {
                return Err(CoreError::ManifestNotFound(
                    image.to_string(),
                    format!("HTTP {s2}: {}", String::from_utf8_lossy(&b2)),
                ));
            }
            (b2, d2)
        } else if !status.is_success() {
            return Err(CoreError::ManifestNotFound(
                image.to_string(),
                format!("HTTP {status}: {}", String::from_utf8_lossy(&body)),
            ));
        } else {
            (body, digest)
        };
        let v: serde_json::Value = serde_json::from_slice(&body)?;
        let media = v
            .get("mediaType")
            .and_then(|m| m.as_str())
            .unwrap_or("")
            .to_string();
        // Manifest list / index → choisir la platform voulue.
        if media == MANIFEST_LIST || media == MANIFEST_OCI_INDEX || v.get("manifests").is_some() {
            let child_digest = select_platform_digest(&v, &self.platform).ok_or_else(|| {
                CoreError::ManifestNotFound(
                    image.to_string(),
                    format!(
                        "aucun manifest pour {}/{}",
                        self.platform.os, self.platform.architecture
                    ),
                )
            })?;
            // Re-requête anonyme puis Bearer si besoin (token scope identique).
            let (s3, w3, b3, d3) = self.get_manifest_body(image, &child_digest, None).await?;
            let (final_body, final_digest) = if s3 == reqwest::StatusCode::UNAUTHORIZED {
                let token = self.bearer_token(image, &w3.unwrap_or_default()).await?;
                let (s4, _, b4, d4) = self
                    .get_manifest_body(image, &child_digest, token.as_deref())
                    .await?;
                if !s4.is_success() {
                    return Err(CoreError::ManifestNotFound(
                        image.to_string(),
                        format!("HTTP {s4}"),
                    ));
                }
                (b4, d4.or(Some(child_digest.clone())))
            } else if !s3.is_success() {
                return Err(CoreError::ManifestNotFound(
                    image.to_string(),
                    format!("HTTP {s3}"),
                ));
            } else {
                (b3, d3.or(Some(child_digest.clone())))
            };
            let manifest: serde_json::Value = serde_json::from_slice(&final_body)?;
            return ResolvedManifest::from_manifest_json(manifest, final_digest);
        }
        ResolvedManifest::from_manifest_json(v, digest)
    }

    /// Télécharge un blob vers `dest`, vérifie sha256:<hex>, émet la progression.
    pub async fn download_blob<F>(
        &self,
        image: &ImageRef,
        digest: &str,
        dest: &std::path::Path,
        mut on_progress: F,
    ) -> Result<(), CoreError>
    where
        F: FnMut(ProgressEvent),
    {
        let hex = digest.strip_prefix("sha256:").ok_or_else(|| {
            CoreError::BadReference(digest.into(), "digest sha256: requis".into())
        })?;
        let url = format!("{}/blobs/{digest}", self.base(image));
        // Essai anonyme puis Bearer.
        let resp = self.inner.get(&url).send().await?;
        let resp = if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
            let header = resp
                .headers()
                .get("www-authenticate")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            let token = self.bearer_token(image, &header).await?;
            let mut req = self.inner.get(&url);
            if let Some(t) = token {
                req = req.bearer_auth(t);
            }
            req.send().await?
        } else {
            resp
        };
        if !resp.status().is_success() {
            return Err(CoreError::Http(format!(
                "blob {digest} HTTP {}",
                resp.status()
            )));
        }
        let total = resp.content_length();
        on_progress(ProgressEvent::BlobStart {
            digest: digest.to_string(),
            size: total,
        });
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = std::fs::File::create(dest)?;
        let mut hasher = sha2::Sha256::new();
        let mut downloaded: u64 = 0;
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(CoreError::from)?;
            use sha2::Digest;
            hasher.update(&chunk);
            use std::io::Write;
            file.write_all(&chunk)?;
            downloaded += chunk.len() as u64;
            on_progress(ProgressEvent::BlobChunk {
                digest: digest.to_string(),
                downloaded,
                total,
            });
        }
        use std::io::Write;
        file.flush()?;
        drop(file);
        let got = hex::encode(hasher.finalize());
        if got != hex {
            let _ = std::fs::remove_file(dest);
            return Err(CoreError::DigestMismatch {
                expected: digest.to_string(),
                got: format!("sha256:{got}"),
            });
        }
        on_progress(ProgressEvent::BlobDone {
            digest: digest.to_string(),
            path: dest.to_path_buf(),
        });
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedManifest {
    pub manifest_digest: Option<String>,
    pub config_digest: String,
    pub config_size: Option<u64>,
    pub layers: Vec<LayerInfo>,
}

#[derive(Debug, Clone)]
pub struct LayerInfo {
    pub digest: String,
    pub size: Option<u64>,
}

impl ResolvedManifest {
    fn from_manifest_json(v: serde_json::Value, digest: Option<String>) -> Result<Self, CoreError> {
        let config_digest = v
            .pointer("/config/digest")
            .and_then(|d| d.as_str())
            .ok_or_else(|| CoreError::Json("manifest sans config.digest".into()))?
            .to_string();
        let config_size = v.pointer("/config/size").and_then(|s| s.as_u64());
        let layers_arr = v
            .get("layers")
            .and_then(|l| l.as_array())
            .ok_or_else(|| CoreError::Json("manifest sans layers[]".into()))?;
        let mut layers = Vec::with_capacity(layers_arr.len());
        for l in layers_arr {
            let d = l
                .get("digest")
                .and_then(|d| d.as_str())
                .ok_or_else(|| CoreError::Json("layer sans digest".into()))?
                .to_string();
            layers.push(LayerInfo {
                digest: d,
                size: l.get("size").and_then(|s| s.as_u64()),
            });
        }
        Ok(Self {
            manifest_digest: digest,
            config_digest,
            config_size,
            layers,
        })
    }
}

/// Choisit le digest enfant correspondant à la platform (exact, puis arm64→amd64 ? non : strict).
/// Ne devine jamais : os ET arch doivent matcher (variante éventuelle acceptée).
pub fn select_platform_digest(index: &serde_json::Value, platform: &Platform) -> Option<String> {
    let manifests = index.get("manifests")?.as_array()?;
    // Passe 1 : match exact os+arch (variante ignorée sauf si présente et compatible).
    for m in manifests {
        let p = m.get("platform")?;
        if p.get("os")?.as_str()? == platform.os
            && p.get("architecture")?.as_str()? == platform.architecture
        {
            if let Some(d) = m.get("digest").and_then(|d| d.as_str()) {
                return Some(d.to_string());
            }
        }
    }
    None
}

/// Parse minimal de `Bearer realm="…",service="…",scope="…"`.
fn parse_www_authenticate(header: &str) -> Option<std::collections::HashMap<String, String>> {
    let header = header.trim();
    let rest = header
        .strip_prefix("Bearer ")
        .or_else(|| header.strip_prefix("bearer "))?;
    let mut map = std::collections::HashMap::new();
    for part in rest.split(',') {
        let part = part.trim();
        let (k, v) = part.split_once('=')?;
        map.insert(k.trim().to_string(), v.trim().trim_matches('"').to_string());
    }
    if map.contains_key("realm") {
        Some(map)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_platform_exact() {
        let v: serde_json::Value = serde_json::json!({
            "manifests": [
                {"digest": "sha256:aaa", "platform": {"os": "linux", "architecture": "amd64"}},
                {"digest": "sha256:bbb", "platform": {"os": "linux", "architecture": "arm64"}}
            ]
        });
        let p = Platform {
            os: "linux".into(),
            architecture: "arm64".into(),
        };
        assert_eq!(
            select_platform_digest(&v, &p).as_deref(),
            Some("sha256:bbb")
        );
    }

    #[test]
    fn parse_bearer() {
        let h = r#"Bearer realm="https://auth.docker.io/token",service="registry.docker.io",scope="repository:library/busybox:pull""#;
        let m = parse_www_authenticate(h).unwrap();
        assert_eq!(m["realm"], "https://auth.docker.io/token");
    }
}
