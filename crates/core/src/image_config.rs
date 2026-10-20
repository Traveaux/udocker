//! Config d'image OCI/Docker (blob config) : Env, Entrypoint, Cmd, User, Workdir.
//! Forme : {"config":{"Env":[],"Entrypoint":[],"Cmd":[],"User":"","WorkingDir":""},...}.
//! Utilisé par le démon pour fusionner défauts image + create (Phase 3).

use crate::errors::CoreError;
use serde::{Deserialize, Serialize};

/// Noms de champs = JSON Docker exact (cf. SDK docker/docker types.ContainerConfig).
/// non_snake_case volontaire pour sérialisation directe.
#[allow(non_snake_case)]
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ImageConfig {
    #[serde(default)]
    pub User: String,
    #[serde(default)]
    pub Env: Vec<String>,
    #[serde(default)]
    pub Entrypoint: Vec<String>,
    #[serde(default)]
    pub Cmd: Vec<String>,
    #[serde(default)]
    pub WorkingDir: String,
    /// Healthcheck Docker (`{"Test":[],"Interval":ns,...}`). Phase 7.
    #[serde(default)]
    pub Healthcheck: Option<HealthcheckCfg>,
}

/// Durée flexible : entier nanosecondes (JSON Docker) ou chaîne "30s"/"1m".
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum FlexDuration {
    Nanos(i64),
    Text(String),
}

impl FlexDuration {
    /// Nanosecondes (0 si illisible).
    pub fn as_nanos(&self) -> i64 {
        match self {
            Self::Nanos(n) => (*n).max(0),
            Self::Text(s) => parse_duration_nanos(s),
        }
    }
}

/// Parse "30s", "500ms", "2m", "1h", "1m30s" → ns.
pub fn parse_duration_nanos(s: &str) -> i64 {
    let s = s.trim();
    if s.is_empty() {
        return 0;
    }
    if let Ok(n) = s.parse::<i64>() {
        return n.max(0); // déjà en ns (format Docker).
    }
    let mut total: i64 = 0;
    let mut num = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() {
            num.push(c);
            continue;
        }
        let mut unit = c.to_string();
        if (c == 'm' || c == 'u' || c == 'n') && chars.peek() == Some(&'s') {
            unit.push(chars.next().unwrap());
        }
        let n: i64 = num.parse().unwrap_or(0);
        num.clear();
        total += match unit.as_str() {
            "h" => n * 3_600_000_000_000,
            "m" => n * 60_000_000_000,
            "s" => n * 1_000_000_000,
            "ms" => n * 1_000_000,
            "us" | "µs" => n * 1_000,
            "ns" => n,
            _ => 0,
        };
    }
    total.max(0)
}

/// Healthcheck Docker (Test ["CMD",...] | ["CMD-SHELL",...] | ["NONE"]).
#[allow(non_snake_case)]
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HealthcheckCfg {
    #[serde(default)]
    pub Test: Vec<String>,
    #[serde(default)]
    pub Interval: Option<FlexDuration>,
    #[serde(default)]
    pub Timeout: Option<FlexDuration>,
    #[serde(default)]
    pub Retries: Option<u32>,
    #[serde(default)]
    pub StartPeriod: Option<FlexDuration>,
}

impl HealthcheckCfg {
    pub fn disabled(&self) -> bool {
        self.Test.first().map(|t| t == "NONE").unwrap_or(false)
    }
    pub fn interval(&self) -> std::time::Duration {
        ns_to_duration(
            self.Interval
                .as_ref()
                .map(|d| d.as_nanos())
                .unwrap_or(30_000_000_000),
        )
    }
    pub fn timeout(&self) -> std::time::Duration {
        ns_to_duration(
            self.Timeout
                .as_ref()
                .map(|d| d.as_nanos())
                .unwrap_or(30_000_000_000),
        )
    }
    pub fn retries(&self) -> u32 {
        self.Retries.unwrap_or(3)
    }
    pub fn start_period(&self) -> std::time::Duration {
        ns_to_duration(self.StartPeriod.as_ref().map(|d| d.as_nanos()).unwrap_or(0))
    }
}

fn ns_to_duration(ns: i64) -> std::time::Duration {
    std::time::Duration::from_nanos(ns.max(0) as u64)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ConfigBlob {
    #[serde(default)]
    config: ImageConfig,
}

impl ImageConfig {
    pub fn from_blob_json(data: &[u8]) -> Result<Self, CoreError> {
        // Certains blobs n'ont pas de sous-objet "config" (schéma minimal) :
        // tente enveloppe puis objet direct.
        if let Ok(wrapped) = serde_json::from_slice::<ConfigBlob>(data) {
            if !wrapped.config.Env.is_empty()
                || !wrapped.config.Entrypoint.is_empty()
                || !wrapped.config.Cmd.is_empty()
                || !wrapped.config.User.is_empty()
                || !wrapped.config.WorkingDir.is_empty()
                || wrapped.config.Healthcheck.is_some()
            {
                return Ok(wrapped.config);
            }
        }
        serde_json::from_slice::<ImageConfig>(data).map_err(CoreError::from)
    }

    /// Fusionne Env image + Env create (create gagne par KEY=).
    pub fn merged_env(&self, extra: &[String]) -> Vec<String> {
        let mut keys: Vec<String> = self
            .Env
            .iter()
            .filter_map(|e| e.split_once('=').map(|(k, _)| k.to_string()))
            .collect();
        let mut out = self.Env.clone();
        for e in extra {
            match e.split_once('=') {
                Some((k, _)) => {
                    if let Some(pos) = keys.iter().position(|x| x == k) {
                        out[pos] = e.clone();
                    } else {
                        keys.push(k.to_string());
                        out.push(e.clone());
                    }
                }
                None => out.push(e.clone()),
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_wrapped_and_merge() {
        let data = br#"{"architecture":"amd64","config":{"User":"","Env":["PATH=/bin","A=1"],"Entrypoint":["/entry.sh"],"Cmd":["run"],"WorkingDir":"/app"}}"#;
        let c = ImageConfig::from_blob_json(data).unwrap();
        assert_eq!(c.Entrypoint, vec!["/entry.sh".to_string()]);
        let merged = c.merged_env(&["A=2".to_string(), "B=3".to_string()]);
        assert!(merged.contains(&"A=2".to_string()));
        assert!(!merged.contains(&"A=1".to_string()));
        assert!(merged.contains(&"B=3".to_string()));
    }
}
