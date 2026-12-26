//! Types d'API Docker face à Wings (Phase 3).
//! Noms de champs = JSON Docker exact (cf. docker/docker v28 types).
//! Source de vérité : references/upstream-wings/environment/docker/*.go.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Unix → RFC3339 UTC (zéro = 0001-01-01T00:00:00Z façon Docker).
fn unix_to_rfc3339(ts: i64) -> String {
    use time::format_description::well_known::Rfc3339;
    time::OffsetDateTime::from_unix_timestamp(ts)
        .ok()
        .and_then(|t| t.format(&Rfc3339).ok())
        .unwrap_or_else(|| "0001-01-01T00:00:00Z".to_string())
}

/// Corps POST /containers/create. Seuls les champs lus par Wings sont typés,
/// le reste est accepté-et-ignoré via flatten (HostConfig partiel ci-dessous).
#[derive(Debug, Clone, Default, Deserialize)]
#[allow(non_snake_case)]
#[allow(clippy::too_many_arguments)]
pub struct CreateBody {
    pub Hostname: Option<String>,
    pub Domainname: Option<String>,
    pub User: Option<String>,
    pub AttachStdin: Option<bool>,
    pub AttachStdout: Option<bool>,
    pub AttachStderr: Option<bool>,
    pub OpenStdin: Option<bool>,
    pub Tty: Option<bool>,
    pub Env: Option<Vec<String>>,
    pub Cmd: Option<Vec<String>>,
    pub Entrypoint: Option<Vec<String>>,
    pub Image: Option<String>,
    pub WorkingDir: Option<String>,
    pub Labels: Option<HashMap<String, String>>,
    pub ExposedPorts: Option<HashMap<String, serde_json::Value>>,
    pub Healthcheck: Option<rudocker_core::image_config::HealthcheckCfg>,
    pub HostConfig: Option<HostConfigBody>,
}

/// Sous-ensemble HostConfig réellement posé par Wings (audit Phase 0).
#[derive(Debug, Clone, Default, Deserialize)]
#[allow(non_snake_case)]
pub struct HostConfigBody {
    pub Binds: Option<Vec<String>>,
    pub Mounts: Option<Vec<MountBody>>,
    pub PortBindings: Option<HashMap<String, Vec<HashMap<String, String>>>>,
    pub Dns: Option<Vec<String>>,
    pub NetworkMode: Option<String>,
    pub UsernsMode: Option<String>,
    pub ReadonlyRootfs: Option<bool>,
    pub Tmpfs: Option<HashMap<String, String>>,
    pub SecurityOpt: Option<Vec<String>>,
    pub CapDrop: Option<Vec<String>>,
    pub LogConfig: Option<serde_json::Value>,
    pub Resources: Option<serde_json::Value>,
    pub RestartPolicy: Option<RestartPolicyBody>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[allow(non_snake_case)]
pub struct MountBody {
    pub Type: Option<String>,
    pub Source: Option<String>,
    pub Target: Option<String>,
    pub ReadOnly: Option<bool>,
}

/// RestartPolicy Docker (Name + MaximumRetryCount). Phase 4.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[allow(non_snake_case)]
pub struct RestartPolicyBody {
    pub Name: Option<String>,
    pub MaximumRetryCount: Option<u32>,
}

/// Corps POST /containers/{id}/exec (ExecOptions du SDK, vérifié v28.5.2).
#[derive(Debug, Clone, Default, Deserialize)]
#[allow(non_snake_case)]
pub struct ExecCreateBody {
    pub User: Option<String>,
    pub Privileged: Option<bool>,
    pub Tty: Option<bool>,
    pub AttachStdin: Option<bool>,
    pub AttachStdout: Option<bool>,
    pub AttachStderr: Option<bool>,
    pub DetachKeys: Option<String>,
    pub Env: Option<Vec<String>>,
    pub WorkingDir: Option<String>,
    pub Cmd: Option<Vec<String>>,
}

/// Corps POST /exec/{id}/start (ExecStartOptions du SDK).
#[derive(Debug, Clone, Default, Deserialize)]
#[allow(non_snake_case)]
pub struct ExecStartBody {
    pub Detach: Option<bool>,
    pub Tty: Option<bool>,
}

/// État healthcheck suivi par le moniteur (Phase 7).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HealthState {
    pub status: String,
    pub failing_streak: u32,
    pub log: std::collections::VecDeque<HealthLog>,
    #[serde(skip)]
    pub next_due_secs: u64,
    #[serde(skip)]
    pub started_secs: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[allow(non_snake_case)] // Champs = JSON Docker exact (Start/End/ExitCode/Output).
pub struct HealthLog {
    pub Start: i64,
    pub End: i64,
    pub ExitCode: i32,
    pub Output: String,
}

impl HealthState {
    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "Status": self.status,
            "FailingStreak": self.failing_streak,
            "Log": self.log,
        })
    }
}

/// Enregistrement exec côté démon (ids perdus au redémarrage, documenté).
#[derive(Debug, Clone)]
pub struct ExecRecord {
    pub id: String,
    pub container_id: String,
    pub cmd: Vec<String>,
    pub env: Vec<(String, String)>,
    pub user: String,
    pub workdir: Option<String>,
    pub tty: bool,
    pub running: bool,
    pub exit_code: Option<i32>,
    pub pid: Option<u32>,
}

/// Événement style Docker pour GET /events. Phase 4.
/// Noms de champs = JSON Docker exact (Type/Action/Actor/time/timeNano).
#[allow(non_snake_case)]
#[derive(Debug, Clone, Serialize)]
pub struct EventRecord {
    pub Type: String,
    pub Action: String,
    pub Actor: serde_json::Value,
    pub status: String,
    pub id: String,
    pub from: String,
    pub time: i64,
    pub timeNano: i64,
}

impl EventRecord {
    pub fn container(action: &str, id: &str, image: &str) -> Self {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        Self {
            Type: "container".to_string(),
            Action: action.to_string(),
            Actor: serde_json::json!({"ID": id, "Attributes": {"image": image}}),
            status: action.to_string(),
            id: id.to_string(),
            from: image.to_string(),
            time: now.as_secs() as i64,
            timeNano: now.as_nanos() as i64,
        }
    }
}

/// Config d'exécution persistée (SQLite config_json + container.json).
/// Champs neutres (noms Rust) — ce n'est pas du JSON Docker.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExecConfig {
    pub env: Vec<String>,
    pub binds: Vec<(String, String)>,
    pub user: String,
    pub workdir: String,
    pub cmd: Vec<String>,
    pub entrypoint: Vec<String>,
    pub hostname: String,
    pub labels: HashMap<String, String>,
    pub network_mode: String,
    /// Politique restart Docker (no|always|unless-stopped|on-failed[:n]). Phase 4.
    #[serde(default)]
    pub restart_policy: String,
    #[serde(default)]
    pub restart_max: u32,
    /// TTY du conteneur (create) : impose le framing brut en attach. Phase 4.
    #[serde(default)]
    pub tty: bool,
    /// Ports hôtes demandés (PortBindings). Phase 6 : contrôle de collision.
    #[serde(default)]
    pub ports: Vec<u16>,
    /// Correspondance complète hôte → conteneur (+ proto) pour le proxy
    /// userspace des paliers sans netns (publiée par Docker `PortBindings`).
    #[serde(default)]
    pub published_ports: Vec<rudocker_network::PublishedPort>,
    /// Healthcheck (image ou create). Phase 7.
    #[serde(default)]
    pub healthcheck: Option<rudocker_core::image_config::HealthcheckCfg>,
    /// Resources brutes (acceptées-ignorées, limites soft documentées). Phase 4.
    #[serde(default)]
    pub resources: serde_json::Value,
}

impl ExecConfig {
    /// Fusionne défauts image + create (create gagne).
    pub fn from_image_and_create(
        image: &rudocker_core::image_config::ImageConfig,
        body: &CreateBody,
    ) -> Self {
        let env = image.merged_env(&body.Env.clone().unwrap_or_default());
        let user = body
            .User
            .clone()
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| image.User.clone());
        let workdir = body
            .WorkingDir
            .clone()
            .filter(|w| !w.is_empty())
            .unwrap_or_else(|| image.WorkingDir.clone());
        let entrypoint = body
            .Entrypoint
            .clone()
            .unwrap_or_else(|| image.Entrypoint.clone());
        // Cmd : create > image. Si Entrypoint create présent sans Cmd, garde Cmd image.
        let cmd = body.Cmd.clone().unwrap_or_else(|| image.Cmd.clone());
        let mut binds = Vec::new();
        if let Some(hc) = &body.HostConfig {
            for b in hc.Binds.clone().unwrap_or_default() {
                if let Some((h, c)) = b.split_once(':') {
                    binds.push((h.to_string(), c.to_string()));
                }
            }
            for m in hc.Mounts.clone().unwrap_or_default() {
                if m.Type.as_deref().unwrap_or("bind") == "bind" {
                    if let (Some(s), Some(t)) = (m.Source, m.Target) {
                        binds.push((s, t));
                    }
                }
            }
        }
        let published_ports = body
            .HostConfig
            .as_ref()
            .and_then(|h| h.PortBindings.as_ref())
            .map(|pb| {
                rudocker_network::published_ports_from_bindings(
                    &serde_json::to_value(pb).unwrap_or(serde_json::Value::Null),
                )
            })
            .unwrap_or_default();
        let mut ports: Vec<u16> = if published_ports.is_empty() {
            body.HostConfig
                .as_ref()
                .and_then(|h| h.PortBindings.as_ref())
                .map(|pb| {
                    rudocker_network::host_ports_from_bindings(
                        &serde_json::to_value(pb).unwrap_or(serde_json::Value::Null),
                    )
                })
                .unwrap_or_default()
        } else {
            published_ports.iter().map(|p| p.host_port).collect()
        };
        ports.sort_unstable();
        ports.dedup();
        Self {
            env,
            binds,
            user,
            workdir,
            cmd,
            entrypoint,
            hostname: body.Hostname.clone().unwrap_or_default(),
            labels: body.Labels.clone().unwrap_or_default(),
            network_mode: body
                .HostConfig
                .as_ref()
                .and_then(|h| h.NetworkMode.clone())
                .unwrap_or_default(),
            restart_policy: body
                .HostConfig
                .as_ref()
                .and_then(|h| h.RestartPolicy.as_ref())
                .and_then(|r| r.Name.clone())
                .unwrap_or_default(),
            restart_max: body
                .HostConfig
                .as_ref()
                .and_then(|h| h.RestartPolicy.as_ref())
                .and_then(|r| r.MaximumRetryCount)
                .unwrap_or(0),
            resources: body
                .HostConfig
                .as_ref()
                .and_then(|h| h.Resources.clone())
                .unwrap_or(serde_json::Value::Null),
            tty: body.Tty.unwrap_or(false),
            healthcheck: body
                .Healthcheck
                .clone()
                .or_else(|| image.Healthcheck.clone()),
            ports,
            published_ports,
        }
    }

    /// Commande finale : entrypoint + cmd (style Docker).
    /// Si entrypoint vide et cmd vide → /bin/sh (repli rudocker).
    pub fn final_argv(&self) -> Vec<String> {
        let mut argv = self.entrypoint.clone();
        argv.extend(self.cmd.clone());
        if argv.is_empty() {
            argv.push("/bin/sh".to_string());
        }
        argv
    }
}

/// Construit le JSON d'inspect façon Docker (champs lus par Wings en Phase 0).
/// Created au format RFC3339 chaîne (le SDK Go l'exige en string).
#[allow(clippy::too_many_arguments)]
pub fn inspect_json(
    id: &str,
    docker_name: &str,
    image_ref: &str,
    created: i64,
    exec: &ExecConfig,
    running: bool,
    pid: u32,
    exit_code: Option<i32>,
    started_at: Option<&str>,
    log_path: &str,
    health: Option<serde_json::Value>,
) -> serde_json::Value {
    serde_json::json!({
        "Id": id,
        "Created": unix_to_rfc3339(created),
        "Name": docker_name,
        "Image": image_ref,
        "Config": {
            "Hostname": exec.hostname,
            "User": exec.user,
            "Env": exec.env,
            "Cmd": exec.cmd,
            "Entrypoint": exec.entrypoint,
            "WorkingDir": exec.workdir,
            "Labels": exec.labels,
            "Tty": true,
            "OpenStdin": true,
        },
        "HostConfig": { "NetworkMode": exec.network_mode },
        "State": {
            "Status": if running { "running" } else if exit_code.is_some() { "exited" } else { "created" },
            "Running": running,
            "Paused": false,
            "Restarting": false,
            "OOMKilled": false,
            "Dead": false,
            "Pid": if running { pid } else { 0 },
            "ExitCode": exit_code.unwrap_or(0),
            "StartedAt": started_at.unwrap_or("0001-01-01T00:00:00Z"),
            "FinishedAt": if running || exit_code.is_none() { "0001-01-01T00:00:00Z" } else { started_at.unwrap_or("0001-01-01T00:00:00Z") },
            "Health": health,
        },
        "LogPath": log_path,
        "Mounts": exec.binds.iter().map(|(s, d)| serde_json::json!({"Source": s, "Destination": d})).collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_body_accepte_wings_installer() {
        // Forme posée par server/install.go (audit Phase 0).
        let body: CreateBody = serde_json::from_value(serde_json::json!({
            "Hostname": "installer",
            "Tty": true, "OpenStdin": true,
            "Cmd": ["/bin/bash", "/mnt/install/install.sh"],
            "Image": "ghcr.io/pterodactyl/installer:alpine",
            "Env": ["A=1"],
            "Labels": {"Service": "Pterodactyl"},
            "HostConfig": {
                "Mounts": [{"Type": "bind", "Source": "/srv", "Target": "/mnt/server"}],
                "NetworkMode": "pterodactyl_nw",
                "CapDrop": ["setpcap"],
            }
        }))
        .unwrap();
        assert_eq!(body.Cmd.unwrap().len(), 2);
        let hc = body.HostConfig.unwrap();
        assert_eq!(hc.Mounts.unwrap().len(), 1);
    }

    #[test]
    fn create_body_port_bindings_vers_published_ports() {
        let body: CreateBody = serde_json::from_value(serde_json::json!({
            "Image": "busybox:latest",
            "HostConfig": {
                "PortBindings": {
                    "8080/tcp": [{"HostPort": "18080"}],
                    "53/udp": [{"HostPort": "15353"}]
                }
            }
        }))
        .unwrap();
        let exec = ExecConfig::from_image_and_create(
            &rudocker_core::image_config::ImageConfig::default(),
            &body,
        );
        assert_eq!(
            exec.published_ports,
            vec![
                rudocker_network::PublishedPort {
                    host_port: 15353,
                    container_port: 53,
                    proto: "udp".into()
                },
                rudocker_network::PublishedPort {
                    host_port: 18080,
                    container_port: 8080,
                    proto: "tcp".into()
                },
            ]
        );
        assert_eq!(exec.ports, vec![15353, 18080]);
        assert!(exec.published_ports[0].needs_proxy());
        assert!(exec.published_ports[1].needs_proxy());
    }

    #[test]
    fn final_argv_entrypoint_plus_cmd() {
        let e = ExecConfig {
            entrypoint: vec!["/entry.sh".into()],
            cmd: vec!["run".into()],
            ..Default::default()
        };
        assert_eq!(
            e.final_argv(),
            vec!["/entry.sh".to_string(), "run".to_string()]
        );
    }
}
