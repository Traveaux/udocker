//! Commandes `rudocker compose` (Phase 7) : up/down/ps/logs en local,
//! sans démon (spawn détaché direct). Politiques restart/healthcheck
//! enregistrées pour le démon ; appliquées seulement sous `rudocker daemon`.

use anyhow::Result;
use rudocker_core::{ImageRef, Platform};
use rudocker_daemon::lifecycle;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use crate::{effective_backend, emit_json, pull_image};

pub(crate) struct Loaded {
    pub file: rudocker_compose::ComposeFile,
    pub project: String,
    pub dir: PathBuf,
    pub vars: HashMap<String, String>,
}

pub(crate) fn load_compose(file_opt: Option<&Path>, project_opt: Option<&str>) -> Result<Loaded> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let path = match file_opt {
        Some(p) => p.to_path_buf(),
        None => {
            let a = cwd.join("docker-compose.yml");
            let b = cwd.join("compose.yml");
            if a.exists() {
                a
            } else if b.exists() {
                b
            } else {
                anyhow::bail!("aucun docker-compose.yml ni compose.yml ici (-f pour préciser)");
            }
        }
    };
    let dir = path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| cwd.clone());
    let mut vars = HashMap::new();
    if let Ok(env) = rudocker_compose::load_env_file(&dir.join(".env")) {
        vars.extend(env);
    }
    let file = rudocker_compose::parse_file(&path, &vars)?;
    let project = match project_opt {
        Some(p) => sanitize_project(p),
        None => sanitize_project(
            dir.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("default"),
        ),
    };
    Ok(Loaded {
        file,
        project,
        dir,
        vars,
    })
}

fn sanitize_project(name: &str) -> String {
    let clean: String = name
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .collect();
    let clean = clean.trim_matches('-').to_string();
    if clean.is_empty() {
        "default".to_string()
    } else {
        clean
    }
}

fn container_name(project: &str, service: &str) -> String {
    format!("{project}-{service}-1")
}

/// Image du service : build si demandé, sinon pull si absente. Retourne ImageRef.
async fn ensure_service_image(
    root: &Path,
    loaded: &Loaded,
    service: &str,
    svc: &rudocker_compose::ComposeService,
    do_build: bool,
    as_json: bool,
) -> Result<ImageRef> {
    if let Some(build) = &svc.build {
        if !do_build {
            // Image taggée attendue (image: ou projet_service).
            if let Some(img) = &svc.image {
                let r = ImageRef::parse(img)?;
                let store = rudocker_core::store::Store::new(root.to_path_buf());
                if store.load_image(&r)?.is_some() {
                    return Ok(r);
                }
                anyhow::bail!("image {img} absente : `compose up --build` pour la construire");
            }
        }
        let context = build
            .context
            .as_ref()
            .map(|c| loaded.dir.join(c))
            .unwrap_or_else(|| loaded.dir.clone());
        let dockerfile = build
            .dockerfile
            .as_ref()
            .map(|d| loaded.dir.join(d))
            .unwrap_or_else(|| context.join("Dockerfile"));
        let tag_str = svc
            .image
            .clone()
            .unwrap_or_else(|| format!("{}_{}:latest", loaded.project, service));
        let tag = ImageRef::parse(&tag_str)?;
        let plat = Platform::default();
        let built = rudocker_build::build(root, &dockerfile, &context, &tag, &plat, |msg| {
            if !as_json {
                eprintln!("  [{service}] {msg}");
            }
        })
        .await
        .map_err(|e| anyhow::anyhow!("build {service} : {e}"))?;
        let store = rudocker_core::store::Store::new(root.to_path_buf());
        if let Some(stored) = store.load_image(&tag)? {
            crate::build_cmd::index_image(root, &stored.meta);
        }
        let _ = built;
        return Ok(tag);
    }
    let img_str = svc
        .image
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("service {service} : ni image: ni build:"))?;
    let img = ImageRef::parse(img_str)?;
    let store = rudocker_core::store::Store::new(root.to_path_buf());
    if store.load_image(&img)?.is_none() {
        pull_image(&img, &Platform::default(), root, as_json).await?;
    }
    Ok(img)
}

/// Ports compose "H:C", "C", "IP:H:C" (+/proto) → correspondance publiée.
fn parse_compose_ports(ports: &[String]) -> Result<Vec<rudocker_network::PublishedPort>> {
    let low_ok = rudocker_runtime::tier::can_bind_low_ports();
    let mut out = Vec::new();
    for p in ports {
        let (mapping, proto) = match p.split_once('/') {
            Some((m, pr)) => (m, pr),
            None => (p.as_str(), "tcp"),
        };
        if proto != "tcp" && proto != "udp" {
            anyhow::bail!("port '{p}' : proto tcp|udp");
        }
        let parts: Vec<&str> = mapping.split(':').collect();
        let (host, container) = match parts.len() {
            1 => continue, // conteneur seul : rien à publier (réseau partagé).
            2 => (parts[0], parts[1]),
            3 => (parts[1], parts[2]),
            _ => anyhow::bail!("port '{p}' : format [ip:]host:conteneur"),
        };
        let host_port: u16 = host
            .parse()
            .map_err(|_| anyhow::anyhow!("port hôte invalide dans '{p}'"))?;
        let container_port: u16 = container
            .parse()
            .map_err(|_| anyhow::anyhow!("port conteneur invalide dans '{p}'"))?;
        if host_port < 1024 && !low_ok {
            anyhow::bail!("port {host_port} <1024 indisponible sans root (palier 4 requis)");
        }
        out.push(rudocker_network::PublishedPort {
            host_port,
            container_port,
            proto: proto.to_string(),
        });
    }
    Ok(out)
}

/// Volume compose → bind hôte:cont. Nommés sous volumes/{project}_{name}/_data.
fn resolve_volume(root: &Path, dir: &Path, project: &str, entry: &str) -> Result<(String, String)> {
    let mut parts = entry.splitn(3, ':');
    let first = parts.next().unwrap_or("");
    let second = parts.next();
    let mode = parts.next().unwrap_or("rw");
    if mode != "rw" && mode != "ro" {
        anyhow::bail!("volume '{entry}' : mode ro|rw");
    }
    if mode == "ro" {
        eprintln!("avertissement: '{entry}' : ro ignoré (binds rw en rootless)");
    }
    match second {
        None => {
            // Anonyme : volume auto.
            let vname = format!("{project}-anon-{}", first.replace('/', "_"));
            let data = root.join("volumes").join(&vname).join("_data");
            std::fs::create_dir_all(&data)?;
            Ok((data.to_string_lossy().to_string(), first.to_string()))
        }
        Some(dst) => {
            if first.starts_with('.')
                || first.starts_with('/')
                || first.starts_with('~')
                || first.contains('/')
            {
                // Bind (relatif au dossier compose).
                let host = if first.starts_with('/') {
                    PathBuf::from(first)
                } else {
                    dir.join(first)
                };
                if !host.exists() {
                    anyhow::bail!("volume '{entry}' : hôte absent ({})", host.display());
                }
                Ok((host.to_string_lossy().to_string(), dst.to_string()))
            } else {
                let vname = format!("{project}_{first}");
                let data = root.join("volumes").join(&vname).join("_data");
                std::fs::create_dir_all(&data)?;
                Ok((data.to_string_lossy().to_string(), dst.to_string()))
            }
        }
    }
}

fn user_labels(svc: &rudocker_compose::ComposeService) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Some(block) = &svc.labels {
        match block {
            rudocker_compose::EnvBlock::Map(m) => {
                for (k, v) in m {
                    out.insert(k.clone(), v.clone().unwrap_or_default());
                }
            }
            rudocker_compose::EnvBlock::List(l) => {
                for e in l {
                    match e.split_once('=') {
                        Some((k, v)) => {
                            out.insert(k.to_string(), v.to_string());
                        }
                        None => {
                            out.insert(e.clone(), String::new());
                        }
                    }
                }
            }
        }
    }
    out
}

fn normalize_restart(s: Option<&str>) -> String {
    match s.unwrap_or("no").to_lowercase().as_str() {
        "no" | "false" | "0" => "no".to_string(),
        "always" | "true" | "1" => "always".to_string(),
        "unless-stopped" => "unless-stopped".to_string(),
        s if s.starts_with("on-failure") || s.starts_with("on-failed") => {
            s.replace("on-failure", "on-failed")
        }
        other => other.to_string(),
    }
}

fn compose_healthcheck(
    svc: &rudocker_compose::ComposeService,
) -> Option<rudocker_core::image_config::HealthcheckCfg> {
    let h = svc.healthcheck.as_ref()?;
    let test = h.test.as_ref().map(|t| t.as_list()).unwrap_or_default();
    if test.is_empty() {
        return None;
    }
    Some(rudocker_core::image_config::HealthcheckCfg {
        Test: test,
        Interval: h
            .interval
            .clone()
            .map(rudocker_core::image_config::FlexDuration::Text),
        Timeout: h
            .timeout
            .clone()
            .map(rudocker_core::image_config::FlexDuration::Text),
        Retries: h.retries,
        StartPeriod: h
            .start_period
            .clone()
            .map(rudocker_core::image_config::FlexDuration::Text),
    })
}

pub(crate) async fn cmd_compose_up(
    root: &Path,
    loaded: &Loaded,
    do_build: bool,
    as_json: bool,
) -> Result<()> {
    let order = rudocker_compose::start_order(&loaded.file)?;
    for service in &order {
        let svc = &loaded.file.services[service];
        if !as_json {
            eprintln!("== {service} ==");
        }
        let img = ensure_service_image(root, loaded, service, svc, do_build, as_json).await?;
        let store = rudocker_core::store::Store::new(root.to_path_buf());
        let stored = store.load_image(&img)?.expect("image assurée");
        let img_cfg = store.load_config(&img).unwrap_or_default();
        let name = container_name(&loaded.project, service);
        // Recrée si existe déjà.
        let conn0 = rudocker_state::open(root)?;
        if let Some(old) = rudocker_state::resolve_container(&conn0, &name)? {
            stop_remove_local(root, &conn0, &old.id).await?;
        }
        let env = rudocker_compose::resolve_env(svc, &loaded.dir, &loaded.vars)?;
        let published_ports = parse_compose_ports(&svc.ports.clone().unwrap_or_default())?;
        let mut binds = Vec::new();
        for v in svc.volumes.clone().unwrap_or_default() {
            binds.push(resolve_volume(root, &loaded.dir, &loaded.project, &v)?);
        }
        let cmd = match &svc.command {
            Some(c) => c.as_list(),
            None => img_cfg.Cmd.clone(),
        };
        let entrypoint = match &svc.entrypoint {
            Some(e) => e.as_list(),
            None => img_cfg.Entrypoint.clone(),
        };
        let mut argv = entrypoint.clone();
        argv.extend(cmd.clone());
        if argv.is_empty() {
            argv.push("/bin/sh".to_string());
        }
        let user = svc.user.clone().unwrap_or_else(|| img_cfg.User.clone());
        let workdir = svc
            .working_dir
            .clone()
            .unwrap_or_else(|| img_cfg.WorkingDir.clone());
        let mut labels = rudocker_compose::standard_labels(&loaded.project, service, 1);
        labels.extend(user_labels(svc));
        let exec_cfg = rudocker_daemon::models::ExecConfig {
            env: img_cfg.merged_env(&env),
            binds: binds.clone(),
            user: user.clone(),
            workdir: workdir.clone(),
            cmd: svc
                .command
                .as_ref()
                .map(|c| c.as_list())
                .unwrap_or_else(|| img_cfg.Cmd.clone()),
            entrypoint: svc
                .entrypoint
                .as_ref()
                .map(|e| e.as_list())
                .unwrap_or_else(|| img_cfg.Entrypoint.clone()),
            hostname: service.clone(),
            labels: labels.clone().into_iter().collect(),
            network_mode: String::new(),
            restart_policy: normalize_restart(svc.restart.as_deref()),
            restart_max: 0,
            resources: serde_json::Value::Null,
            tty: false,
            ports: {
                let mut v: Vec<u16> = published_ports.iter().map(|p| p.host_port).collect();
                v.sort_unstable();
                v.dedup();
                v
            },
            published_ports: published_ports.clone(),
            healthcheck: compose_healthcheck(svc),
        };
        let backend = effective_backend(root, "auto")?;
        let id = rudocker_core::generate_id();
        let src = rudocker_core::container::extracted_dir(
            root,
            &img,
            &stored.meta.platform_os,
            &stored.meta.platform_arch,
        );
        let spec = rudocker_core::container::create_container(
            root,
            &id,
            Some(&name),
            &img,
            &src,
            &backend,
            Some(rudocker_core::container::ContainerSource {
                kind: "image".to_string(),
                reference: img.to_string(),
            }),
        )?;
        let conn = rudocker_state::open(root)?;
        rudocker_state::insert_container(
            &conn,
            rudocker_state::NewContainer {
                id: &spec.id,
                name: spec.name.as_deref(),
                image_reference: &spec.image_reference,
                backend: &spec.backend,
            },
        )?;
        let exec_json = serde_json::to_string(&exec_cfg)?;
        rudocker_state::set_container_config(&conn, &spec.id, &exec_json)?;
        rudocker_state::set_restart_policy(&conn, &spec.id, &exec_cfg.restart_policy)?;
        start_detached_local(root, &conn, &spec.id, &exec_cfg, &backend).await?;
        if !as_json {
            println!("{service} → {name} ({})", &spec.id[..12.min(spec.id.len())]);
        }
    }
    if as_json {
        emit_json(&serde_json::json!({"project": loaded.project, "started": order}));
    }
    Ok(())
}

/// Démarrage détaché local (sans démon) : proot/bwrap direct, OCI via bundle.
async fn start_detached_local(
    root: &Path,
    conn: &rusqlite::Connection,
    id: &str,
    exec: &rudocker_daemon::models::ExecConfig,
    backend: &str,
) -> Result<()> {
    let default_children =
        std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
    let rootfs = rudocker_core::container::container_rootfs(root, id);
    let env: Vec<(String, String)> = exec
        .env
        .iter()
        .filter_map(|e| {
            e.split_once('=')
                .map(|(k, v)| (k.to_string(), v.to_string()))
        })
        .collect();
    let mut argv = exec.entrypoint.clone();
    argv.extend(exec.cmd.clone());
    if argv.is_empty() {
        argv.push("/bin/sh".to_string());
    }
    // Contrôle/convivialité des ports composés avant lancement (le helper
    // proxy les relie aux ports conteneur quand hôte ≠ conteneur).
    if !exec.published_ports.is_empty() {
        let low_ok = rudocker_runtime::tier::can_bind_low_ports();
        for p in &exec.published_ports {
            if p.host_port < 1024 && !low_ok {
                anyhow::bail!("port {} <1024 indisponible sans root", p.host_port);
            }
            let free = if p.proto == "udp" {
                rudocker_network::udp_v4_free(p.host_port)
            } else {
                rudocker_network::tcp_v4_free(p.host_port)
            };
            if !free {
                anyhow::bail!("port {} ({}) déjà alloué sur l'hôte", p.host_port, p.proto);
            }
        }
    }
    if crate::is_oci_backend(backend) {
        use rudocker_runtime::oci;
        let bin =
            oci::find_named(backend).ok_or_else(|| anyhow::anyhow!("{backend} introuvable"))?;
        let (uid, gid) = crate::parse_user_flag(if exec.user.is_empty() {
            None
        } else {
            Some(exec.user.as_str())
        });
        let opts = oci::OciOptions {
            hostname: exec.hostname.clone(),
            args: argv,
            env: exec.env.clone(),
            workdir: exec.workdir.clone(),
            uid,
            gid,
            binds: exec.binds.clone(),
            tmpfs: vec![],
            readonly_rootfs: false,
            no_new_privs: true,
            ..Default::default()
        };
        let container_dir = rudocker_core::container::container_dir(root, id);
        let run = lifecycle::OciRunSpec {
            bin,
            container_dir,
            rootfs,
            cgroup_path: oci::default_cgroup_path(id),
            opts,
        };
        let (pid, started, _writer) =
            match lifecycle::spawn_oci_detached(root, id, &run, &default_children)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?
            {
                lifecycle::OciStarted::Running {
                    pid,
                    started,
                    writer,
                } => (pid, started, writer),
                // One-shot compose : marqué exited, code inconnu (voir logs).
                lifecycle::OciStarted::ExitedEarly => {
                    eprintln!("avertissement: {id} terminé aussitôt (code inconnu, voir logs)");
                    let _ = rudocker_state::set_exited(conn, id, -1);
                    return Ok(());
                }
            };
        finish_started(root, conn, id, pid, &started)?;
        spawn_proxy_helpers(exec, pid)?;
        return Ok(());
    }
    let spec = lifecycle::SpawnSpec {
        id: id.to_string(),
        backend: backend.to_string(),
        rootfs,
        binds: exec.binds.clone(),
        workdir: if exec.workdir.is_empty() {
            None
        } else {
            Some(exec.workdir.clone())
        },
        emulate_root: exec.user == "root" || exec.user == "0",
        user: exec.user.clone(),
        limits: rudocker_daemon::limits_from_resources(&exec.resources),
        env,
        argv,
    };
    let (pid, started, _writer) = lifecycle::spawn_detached(root, id, &spec, &default_children)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    finish_started(root, conn, id, pid, &started)?;
    spawn_proxy_helpers(exec, pid)
}

/// Lance les helpers `__net-proxy` détachés pour les mappings hôte ≠ conteneur.
fn spawn_proxy_helpers(exec: &rudocker_daemon::models::ExecConfig, pid: u32) -> Result<()> {
    let exe = std::env::current_exe().map_err(|e| anyhow::anyhow!("exe rudocker : {e}"))?;
    for p in &exec.published_ports {
        if !p.needs_proxy() {
            continue;
        }
        let child = std::process::Command::new(&exe)
            .arg("__net-proxy")
            .arg(pid.to_string())
            .arg(&p.proto)
            .arg(p.host_port.to_string())
            .arg(p.container_port.to_string())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| anyhow::anyhow!("spawn proxy port {} : {e}", p.host_port))?;
        // Détaché : on ne wait pas ; le helper sort quand le PID conteneur meurt.
        drop(child);
    }
    Ok(())
}

fn finish_started(
    root: &Path,
    conn: &rusqlite::Connection,
    id: &str,
    pid: u32,
    started: &str,
) -> Result<()> {
    let log = lifecycle::log_path_for(root, id)
        .to_string_lossy()
        .to_string();
    rudocker_state::set_running(conn, id, pid, started, &log)?;
    Ok(())
}

async fn stop_remove_local(root: &Path, conn: &rusqlite::Connection, id: &str) -> Result<()> {
    let row = rudocker_state::resolve_container(conn, id)?
        .ok_or_else(|| anyhow::anyhow!("conteneur '{id}' introuvable"))?;
    // Vivant ? (CLI locale : pas de handles, test PID direct.)
    let running = row.status == "running" && row.pid.map(lifecycle::is_alive).unwrap_or(false);
    if running {
        if let Some(pid) = row.pid {
            lifecycle::stop_gracefully(pid, 5).await;
        }
        let _ = rudocker_state::set_exited(conn, &row.id, 143);
    }
    if crate::is_oci_backend(&row.backend) {
        if let Some(bin) = rudocker_runtime::oci::find_named(&row.backend) {
            lifecycle::oci_delete(&bin, &row.id).await;
        }
    }
    rudocker_core::container::remove_container_tree(root, &row.id)?;
    rudocker_state::remove_container(conn, &row.id)?;
    Ok(())
}

pub(crate) async fn cmd_compose_down(
    root: &Path,
    loaded: &Loaded,
    with_volumes: bool,
    as_json: bool,
) -> Result<()> {
    let mut order = rudocker_compose::start_order(&loaded.file)?;
    order.reverse();
    let conn = rudocker_state::open(root)?;
    let mut removed = Vec::new();
    for service in &order {
        let name = container_name(&loaded.project, service);
        if rudocker_state::resolve_container(&conn, &name)?.is_some() {
            stop_remove_local(root, &conn, &name).await?;
            removed.push(name.clone());
            if !as_json {
                println!("{service} arrêté et supprimé");
            }
        }
    }
    if with_volumes {
        let base = root.join("volumes");
        if let Ok(entries) = std::fs::read_dir(&base) {
            for e in entries.flatten() {
                let n = e.file_name().to_string_lossy().to_string();
                if n.starts_with(&format!("{}_", loaded.project))
                    || n.starts_with(&format!("{}-", loaded.project))
                {
                    let _ = std::fs::remove_dir_all(e.path());
                }
            }
        }
    }
    if as_json {
        emit_json(&serde_json::json!({"project": loaded.project, "removed": removed}));
    }
    Ok(())
}

pub(crate) fn cmd_compose_ps(root: &Path, loaded: &Loaded, as_json: bool) -> Result<()> {
    let conn = rudocker_state::open(root)?;
    let list = rudocker_state::list_containers(&conn)?;
    let mut rows = Vec::new();
    for row in &list {
        let exec: rudocker_daemon::models::ExecConfig =
            serde_json::from_str(&row.config_json).unwrap_or_default();
        if exec
            .labels
            .get("com.docker.compose.project")
            .map(String::as_str)
            != Some(loaded.project.as_str())
        {
            continue;
        }
        rows.push((row, exec));
    }
    if as_json {
        emit_json(&serde_json::json!(rows
            .iter()
            .map(|(r, _)| r)
            .collect::<Vec<_>>()));
    } else {
        println!(
            "{:<14} {:<12} {:<8} {:<10}",
            "NOM", "SERVICE", "BACKEND", "STATUT"
        );
        for (r, e) in &rows {
            println!(
                "{:<14} {:<12} {:<8} {:<10}",
                r.name.clone().unwrap_or_default(),
                e.labels
                    .get("com.docker.compose.service")
                    .cloned()
                    .unwrap_or_default(),
                r.backend,
                r.status,
            );
        }
    }
    Ok(())
}

pub(crate) fn cmd_compose_logs(
    root: &Path,
    loaded: &Loaded,
    service: Option<&str>,
    as_json: bool,
) -> Result<()> {
    let conn = rudocker_state::open(root)?;
    let list = rudocker_state::list_containers(&conn)?;
    let mut out = Vec::new();
    for row in &list {
        let exec: rudocker_daemon::models::ExecConfig =
            serde_json::from_str(&row.config_json).unwrap_or_default();
        if exec
            .labels
            .get("com.docker.compose.project")
            .map(String::as_str)
            != Some(loaded.project.as_str())
        {
            continue;
        }
        if let Some(svc) = service {
            if exec
                .labels
                .get("com.docker.compose.service")
                .map(String::as_str)
                != Some(svc)
            {
                continue;
            }
        }
        let name = row.name.clone().unwrap_or_else(|| row.id.clone());
        let log_path = row
            .log_path
            .clone()
            .map(PathBuf::from)
            .unwrap_or_else(|| lifecycle::log_path_for(root, &row.id));
        let text = rudocker_daemon::lifecycle::read_tail(&log_path, "100").unwrap_or_default();
        if as_json {
            out.push(serde_json::json!({"service": exec.labels.get("com.docker.compose.service"), "name": name, "log": text}));
        } else {
            for line in text.lines() {
                println!("{name} | {line}");
            }
        }
    }
    if as_json {
        emit_json(&serde_json::json!(out));
    }
    Ok(())
}
