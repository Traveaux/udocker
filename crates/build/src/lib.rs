//! rudocker-build Phase 7 : Dockerfile basique sans BuildKit.
//! Supporté : FROM (image pullée ou `scratch`), ARG, ENV, WORKDIR, USER,
//! COPY, ADD (local + URL http, extraction tar locale), RUN (shell/exec via
//! backend proot/bwrap), CMD, ENTRYPOINT, EXPOSE, LABEL, VOLUME, HEALTHCHECK.
//! Non supporté (documenté, warning) : ONBUILD, STOPSIGNAL, SHELL, MAINTAINER,
//! `.dockerignore`, cache de couches (une seule couche squashée), multi-stage
//! (seul le dernier FROM est construit, les précédents sont ignorés).

use rudocker_core::image_config::{FlexDuration, HealthcheckCfg};
use std::path::{Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum BuildError {
    #[error("dockerfile: {0}")]
    Parse(String),
    #[error("build: {0}")]
    Build(String),
    #[error("io: {0}")]
    Io(String),
    #[error("réseau: {0}")]
    Http(String),
    #[error("core: {0}")]
    Core(String),
}

impl From<std::io::Error> for BuildError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e.to_string())
    }
}

impl From<rudocker_core::CoreError> for BuildError {
    fn from(e: rudocker_core::CoreError) -> Self {
        Self::Core(e.to_string())
    }
}

impl From<reqwest::Error> for BuildError {
    fn from(e: reqwest::Error) -> Self {
        Self::Http(e.to_string())
    }
}

// ---------------------------------------------------------------- parser

#[derive(Debug, Clone)]
pub enum Instr {
    From {
        image: String,
    },
    Arg {
        name: String,
        default: Option<String>,
    },
    Env(Vec<(String, String)>),
    Workdir(String),
    User(String),
    Copy {
        srcs: Vec<String>,
        dest: String,
    },
    Add {
        srcs: Vec<String>,
        dest: String,
    },
    Run(Vec<String>),
    Cmd(Vec<String>),
    Entrypoint(Vec<String>),
    Expose(Vec<String>),
    Label(Vec<(String, String)>),
    Volume(Vec<String>),
    Healthcheck(HealthcheckCfg),
    Ignored {
        kind: String,
        rest: String,
    },
}

/// Découpe en tenant compte des guillemets + continuations `\` + `#` commentaires.
fn tokenize_line(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote = None;
    let mut it = line.chars().peekable();
    let mut started = false;
    for c in it.by_ref() {
        match (c, quote) {
            ('\'', None) => {
                quote = Some('\'');
                started = true;
            }
            ('"', None) => {
                quote = Some('"');
                started = true;
            }
            (q, Some(open)) if c == q && open == c => quote = None,
            ('#', None) if !started || cur.is_empty() => break,
            (' ', None) | ('\t', None) => {
                if started || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                    started = false;
                }
            }
            _ => {
                started = true;
                cur.push(c);
            }
        }
    }
    if started || !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Forme exec JSON `["a","b"]` (brut) ou shell (ligne brute via /bin/sh -c).
/// La forme shell DOIT garder la ligne brute (espaces, `>`, `&&`, quotes).
fn parse_cmd_raw(raw: &str) -> Vec<String> {
    let raw = raw.trim();
    if raw.starts_with('[') {
        if let Ok(v) = serde_json::from_str::<Vec<String>>(raw) {
            return v;
        }
    }
    vec!["/bin/sh".to_string(), "-c".to_string(), raw.to_string()]
}

fn parse_kv_pair(s: &str) -> Option<(String, String)> {
    s.split_once('=')
        .map(|(k, v)| (k.to_string(), v.to_string()))
}

pub fn parse_dockerfile(text: &str) -> Result<Vec<Instr>, BuildError> {
    // Joint les continuations backslash.
    let mut lines: Vec<String> = Vec::new();
    let mut acc = String::new();
    for raw in text.lines() {
        let line = raw.trim_end();
        if let Some(stripped) = line.strip_suffix('\\') {
            acc.push_str(stripped);
            acc.push(' ');
        } else {
            acc.push_str(line);
            lines.push(std::mem::take(&mut acc));
        }
    }
    if !acc.trim().is_empty() {
        lines.push(acc);
    }
    let mut instrs = Vec::new();
    for line in lines {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let toks = tokenize_line(line);
        if toks.is_empty() {
            continue;
        }
        let kind = toks[0].to_uppercase();
        let args = &toks[1..];
        match kind.as_str() {
            "FROM" => {
                let image = args
                    .iter()
                    .find(|a| !a.starts_with("--"))
                    .cloned()
                    .ok_or_else(|| BuildError::Parse("FROM sans image".to_string()))?;
                instrs.push(Instr::From { image });
            }
            "ARG" => {
                let a = args.join(" ");
                match a.split_once('=') {
                    Some((n, d)) => instrs.push(Instr::Arg {
                        name: n.trim().to_string(),
                        default: Some(d.trim().to_string()),
                    }),
                    None => instrs.push(Instr::Arg {
                        name: a.trim().to_string(),
                        default: None,
                    }),
                }
            }
            "ENV" => {
                // Deux formes : `ENV K=V K2=V2` et `ENV K valeur reste`.
                if args.iter().any(|a| a.contains('=')) {
                    let mut pairs = Vec::new();
                    for a in args {
                        pairs.push(
                            parse_kv_pair(a).ok_or_else(|| {
                                BuildError::Parse(format!("ENV invalide : '{a}'"))
                            })?,
                        );
                    }
                    instrs.push(Instr::Env(pairs));
                } else if args.len() >= 2 {
                    instrs.push(Instr::Env(vec![(args[0].clone(), args[1..].join(" "))]));
                } else {
                    return Err(BuildError::Parse("ENV incomplet".to_string()));
                }
            }
            "WORKDIR" => instrs.push(Instr::Workdir(args.join(" "))),
            "USER" => instrs.push(Instr::User(args.join(" "))),
            "COPY" | "ADD" => {
                let files: Vec<String> = args
                    .iter()
                    .filter(|a| !a.starts_with("--"))
                    .cloned()
                    .collect();
                if files.len() < 2 {
                    return Err(BuildError::Parse(format!("{kind} : src + dest requis")));
                }
                let dest = files.last().cloned().unwrap();
                let srcs = files[..files.len() - 1].to_vec();
                if kind == "COPY" {
                    instrs.push(Instr::Copy { srcs, dest });
                } else {
                    instrs.push(Instr::Add { srcs, dest });
                }
            }
            "RUN" => {
                let raw = line[toks[0].len()..].trim();
                instrs.push(Instr::Run(parse_cmd_raw(raw)))
            }
            "CMD" => {
                let raw = line[toks[0].len()..].trim();
                instrs.push(Instr::Cmd(parse_cmd_raw(raw)))
            }
            "ENTRYPOINT" => {
                let raw = line[toks[0].len()..].trim();
                instrs.push(Instr::Entrypoint(parse_cmd_raw(raw)))
            }
            "EXPOSE" => instrs.push(Instr::Expose(args.to_vec())),
            "LABEL" => {
                let mut pairs = Vec::new();
                for a in args {
                    pairs.push(
                        parse_kv_pair(a)
                            .ok_or_else(|| BuildError::Parse(format!("LABEL invalide : '{a}'")))?,
                    );
                }
                instrs.push(Instr::Label(pairs));
            }
            "VOLUME" => instrs.push(Instr::Volume(args.to_vec())),
            "HEALTHCHECK" => {
                let raw = line[toks[0].len()..].trim();
                instrs.push(Instr::Healthcheck(parse_healthcheck_raw(raw)?))
            }
            other => instrs.push(Instr::Ignored {
                kind: other.to_string(),
                rest: args.join(" "),
            }),
        }
    }
    if !instrs.iter().any(|i| matches!(i, Instr::From { .. })) {
        return Err(BuildError::Parse("FROM manquant".to_string()));
    }
    Ok(instrs)
}

/// HEALTHCHECK sur ligne brute : options `--k=v` puis `CMD ...` / `CMD-SHELL ...` / `NONE`.
/// CMD-SHELL garde la ligne brute (redir, quotes) ; CMD accepte JSON ou tokens.
fn parse_healthcheck_raw(raw: &str) -> Result<HealthcheckCfg, BuildError> {
    let toks = tokenize_line(raw);
    let mut cfg = HealthcheckCfg::default();
    let mut i = 0;
    while i < toks.len() && toks[i].starts_with("--") {
        let (k, v) = toks[i].split_once('=').ok_or_else(|| {
            BuildError::Parse(format!("HEALTHCHECK option sans = : '{}'", toks[i]))
        })?;
        match k {
            "--interval" => cfg.Interval = Some(FlexDuration::Text(v.to_string())),
            "--timeout" => cfg.Timeout = Some(FlexDuration::Text(v.to_string())),
            "--retries" => {
                cfg.Retries = Some(
                    v.parse()
                        .map_err(|_| BuildError::Parse("--retries entier requis".to_string()))?,
                )
            }
            "--start-period" => cfg.StartPeriod = Some(FlexDuration::Text(v.to_string())),
            other => {
                return Err(BuildError::Parse(format!(
                    "HEALTHCHECK option inconnue '{other}'"
                )));
            }
        }
        i += 1;
    }
    let rest = toks[i..].to_vec();
    if rest.first().map(String::as_str) == Some("NONE") {
        cfg.Test = vec!["NONE".to_string()];
        return Ok(cfg);
    }
    match rest.first().map(String::as_str) {
        Some("CMD-SHELL") => {
            // Ligne brute après CMD-SHELL (préserve tout).
            let marker = "CMD-SHELL";
            let pos = raw.find(marker).expect("CMD-SHELL vérifié");
            cfg.Test = vec![
                "CMD-SHELL".to_string(),
                raw[pos + marker.len()..].trim().to_string(),
            ];
            Ok(cfg)
        }
        Some("CMD") => {
            let body = &rest[1..];
            if body.len() == 1 && body[0].starts_with('[') {
                cfg.Test = std::iter::once("CMD".to_string())
                    .chain(serde_json::from_str::<Vec<String>>(&body[0]).map_err(|_| {
                        BuildError::Parse("HEALTHCHECK CMD JSON invalide".to_string())
                    })?)
                    .collect();
            } else {
                cfg.Test = std::iter::once("CMD".to_string())
                    .chain(body.iter().cloned())
                    .collect();
            }
            Ok(cfg)
        }
        _ => Err(BuildError::Parse(
            "HEALTHCHECK : CMD, CMD-SHELL ou NONE requis".to_string(),
        )),
    }
}

// ---------------------------------------------------------------- builder

pub struct BuildConfig {
    pub env: Vec<(String, String)>,
    pub workdir: String,
    pub user: String,
    pub cmd: Vec<String>,
    pub entrypoint: Vec<String>,
    pub labels: Vec<(String, String)>,
    pub exposed: Vec<String>,
    pub healthcheck: Option<HealthcheckCfg>,
}

impl Default for BuildConfig {
    fn default() -> Self {
        Self {
            env: vec![(
                "PATH".to_string(),
                "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_string(),
            )],
            workdir: "/".to_string(),
            user: String::new(),
            cmd: Vec::new(),
            entrypoint: Vec::new(),
            labels: Vec::new(),
            exposed: Vec::new(),
            healthcheck: None,
        }
    }
}

pub struct BuiltImage {
    pub reference: String,
    pub config_digest: String,
    pub layers: Vec<String>,
    pub rootfs: PathBuf,
    pub meta_path: PathBuf,
}

fn expand_vars(s: &str, vars: &std::collections::HashMap<String, String>) -> String {
    // $VAR et ${VAR} simples (build).
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '$' {
            out.push(c);
            continue;
        }
        match it.peek() {
            Some('{') => {
                it.next();
                let mut name = String::new();
                for ch in it.by_ref() {
                    if ch == '}' {
                        break;
                    }
                    name.push(ch);
                }
                out.push_str(vars.get(&name).map(String::as_str).unwrap_or(""));
            }
            Some(c) if c.is_alphanumeric() || *c == '_' => {
                let mut name = String::new();
                while let Some(c) = it.peek() {
                    if c.is_alphanumeric() || *c == '_' {
                        name.push(*c);
                        it.next();
                    } else {
                        break;
                    }
                }
                out.push_str(vars.get(&name).map(String::as_str).unwrap_or(""));
            }
            _ => out.push('$'),
        }
    }
    out
}

fn env_map(
    cfg: &BuildConfig,
    args: &std::collections::HashMap<String, String>,
) -> std::collections::HashMap<String, String> {
    let mut m: std::collections::HashMap<String, String> = cfg.env.iter().cloned().collect();
    for (k, v) in args {
        m.entry(k.clone()).or_insert_with(|| v.clone());
    }
    m
}

/// Construit l'image : travaille dans `<root>/build/<id>/ROOT`, finalise en
/// image locale (1 couche squashée + config). `on_step` reçoit les logs humains.
pub async fn build<F>(
    root: &Path,
    dockerfile: &Path,
    context: &Path,
    tag: &rudocker_core::reference::ImageRef,
    platform: &rudocker_core::reference::Platform,
    mut on_step: F,
) -> Result<BuiltImage, BuildError>
where
    F: FnMut(&str),
{
    let text = std::fs::read_to_string(dockerfile)
        .map_err(|e| BuildError::Parse(format!("lecture Dockerfile : {e}")))?;
    let instrs = parse_dockerfile(&text)?;
    // Dernier FROM gagne (multi-stage non supporté, documenté).
    let from_image = instrs
        .iter()
        .rev()
        .find_map(|i| match i {
            Instr::From { image } => Some(image.clone()),
            _ => None,
        })
        .expect("FROM vérifié au parse");
    let build_id = rudocker_core::generate_id();
    let work = root.join("build").join(&build_id);
    let work_root = work.join("ROOT");
    std::fs::create_dir_all(&work_root)?;
    // Base : scratch (vide) ou image pullée.
    let mut base_env: Vec<String> = Vec::new();
    let mut base_cfg = BuildConfig::default();
    if from_image.to_lowercase() != "scratch" {
        let base_ref = rudocker_core::reference::ImageRef::parse(&from_image)
            .map_err(|e| BuildError::Parse(format!("FROM invalide : {e}")))?;
        let store = rudocker_core::store::Store::new(root.to_path_buf());
        if store.load_image(&base_ref)?.is_none() {
            on_step(&format!("pull {from_image} (FROM)…"));
            rudocker_core::pull::pull(&base_ref, platform, root, |_| {})
                .await
                .map_err(|e| BuildError::Build(format!("pull FROM : {e}")))?;
        }
        let stored = store
            .load_image(&base_ref)?
            .ok_or_else(|| BuildError::Build("image FROM absente après pull".to_string()))?;
        let src = rudocker_core::container::extracted_dir(
            root,
            &base_ref,
            &stored.meta.platform_os,
            &stored.meta.platform_arch,
        );
        copy_dir_all(&src, &work_root).map_err(|e| BuildError::Build(e.to_string()))?;
        if let Some(cfg) = store.load_config(&base_ref) {
            base_env = cfg.Env.clone();
            base_cfg.user = cfg.User.clone();
            base_cfg.workdir = if cfg.WorkingDir.is_empty() {
                "/".to_string()
            } else {
                cfg.WorkingDir.clone()
            };
            base_cfg.entrypoint = cfg.Entrypoint.clone();
            base_cfg.cmd = cfg.Cmd.clone();
            base_cfg.healthcheck = cfg.Healthcheck.clone();
        }
    }
    let mut cfg = BuildConfig {
        env: base_env
            .iter()
            .filter_map(|e| {
                e.split_once('=')
                    .map(|(k, v)| (k.to_string(), v.to_string()))
            })
            .collect(),
        ..base_cfg
    };
    if cfg.env.is_empty() {
        cfg.env = BuildConfig::default().env;
    }
    let mut build_args: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    // Backend RUN : résolu par les paliers de privilèges (auto = plus haut
    // palier disponible : natif userns/root, sinon proot, sinon direct dégradé).
    let (build_tier, build_kind) = rudocker_runtime::tier::resolve(root, "auto")
        .map_err(|e| BuildError::Build(format!("backend RUN : {e}")))?;
    let backend = match build_kind {
        rudocker_runtime::BackendKind::Proot => "proot",
        rudocker_runtime::BackendKind::Native => "native",
        rudocker_runtime::BackendKind::Direct => "direct",
        other => {
            return Err(BuildError::Build(format!(
                "backend RUN '{other}' non supporté pour build (native|proot|direct)"
            )))
        }
    }
    .to_string();
    if build_tier == rudocker_runtime::Tier::Direct {
        on_step(
            "avertissement: palier 0 (direct) pour RUN — sans isolation, les chemins absolus voient l'hôte",
        );
    }
    for instr in &instrs {
        match instr {
            Instr::From { .. } => {}
            Instr::Arg { name, default } => {
                if !build_args.contains_key(name) {
                    if let Some(d) = default {
                        build_args.insert(name.clone(), d.clone());
                    }
                }
            }
            Instr::Env(pairs) => {
                let vars = env_map(&cfg, &build_args);
                for (k, v) in pairs {
                    let v = expand_vars(v, &vars);
                    if let Some(pos) = cfg.env.iter().position(|(ek, _)| ek == k) {
                        cfg.env[pos].1 = v.clone();
                    } else {
                        cfg.env.push((k.clone(), v.clone()));
                    }
                    build_args.remove(k);
                }
            }
            Instr::Workdir(w) => {
                let vars = env_map(&cfg, &build_args);
                let mut w = expand_vars(w, &vars);
                if !w.starts_with('/') {
                    w = format!("{}/{}", cfg.workdir.trim_end_matches('/'), w);
                }
                cfg.workdir = w;
                std::fs::create_dir_all(work_root.join(cfg.workdir.trim_start_matches('/')))?;
            }
            Instr::User(u) => cfg.user = u.clone(),
            Instr::Copy { srcs, dest } => {
                let vars = env_map(&cfg, &build_args);
                let dest = expand_vars(dest, &vars);
                copy_from_context(context, srcs, &dest, &work_root, &vars)?;
                on_step(&format!("COPY {} → {dest}", srcs.join(",")));
            }
            Instr::Add { srcs, dest } => {
                let vars = env_map(&cfg, &build_args);
                let dest = expand_vars(dest, &vars);
                add_from_context(context, srcs, &dest, &work_root, &vars).await?;
                on_step(&format!("ADD {} → {dest}", srcs.join(",")));
            }
            Instr::Run(cmd) => {
                let vars = env_map(&cfg, &build_args);
                let cmd: Vec<String> = cmd.iter().map(|c| expand_vars(c, &vars)).collect();
                on_step(&format!("RUN {}", cmd.join(" ")));
                let code =
                    run_in_rootfs(root, build_tier, backend.as_str(), &work_root, &cfg, &cmd)
                        .await?;
                if code != 0 {
                    return Err(BuildError::Build(format!("RUN exit {code}")));
                }
            }
            Instr::Cmd(c) => cfg.cmd = c.clone(),
            Instr::Entrypoint(e) => cfg.entrypoint = e.clone(),
            Instr::Expose(p) => cfg.exposed.extend(p.clone()),
            Instr::Label(pairs) => cfg.labels.extend(pairs.clone()),
            Instr::Volume(_) => {}
            Instr::Healthcheck(h) => cfg.healthcheck = Some(h.clone()),
            Instr::Ignored { kind, .. } => {
                on_step(&format!("avertissement: {kind} ignoré (non supporté)"));
            }
        }
    }
    finalize(root, &work, &work_root, tag, &cfg, &mut on_step).await
}

fn copy_dir_all(src: &Path, dst: &Path) -> Result<(), BuildError> {
    let mut links: std::collections::HashMap<(u64, u64), PathBuf> =
        std::collections::HashMap::new();
    copy_inner(src, dst, &mut links)
}

fn copy_inner(
    src: &Path,
    dst: &Path,
    links: &mut std::collections::HashMap<(u64, u64), PathBuf>,
) -> Result<(), BuildError> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let sp = entry.path();
        let dp = dst.join(entry.file_name());
        let meta = std::fs::symlink_metadata(&sp)?;
        if meta.file_type().is_symlink() {
            let target = std::fs::read_link(&sp)?;
            #[cfg(unix)]
            std::os::unix::fs::symlink(&target, &dp)?;
        } else if meta.is_dir() {
            copy_inner(&sp, &dp, links)?;
        } else {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let key = (meta.dev(), meta.ino());
                if let Some(first) = links.get(&key) {
                    std::fs::hard_link(first, &dp)?;
                    continue;
                }
                std::fs::copy(&sp, &dp)?;
                std::fs::set_permissions(&dp, meta.permissions())?;
                links.insert(key, dp);
            }
            #[cfg(not(unix))]
            {
                std::fs::copy(&sp, &dp)?;
            }
        }
    }
    Ok(())
}

fn copy_from_context(
    context: &Path,
    srcs: &[String],
    dest: &str,
    work_root: &Path,
    vars: &std::collections::HashMap<String, String>,
) -> Result<(), BuildError> {
    let dest = dest.trim_start_matches('/');
    let multiple = srcs.len() > 1;
    for src in srcs {
        let src = expand_vars(src, vars);
        if src.starts_with("http://") || src.starts_with("https://") {
            return Err(BuildError::Build(format!(
                "COPY n'accepte pas d'URL (utilisez ADD) : {src}"
            )));
        }
        let host = context.join(src.trim_start_matches('/'));
        if !host.exists() {
            return Err(BuildError::Build(format!("COPY source absente : {src}")));
        }
        // Garde-fou : reste dans le contexte.
        let canon_ctx = context
            .canonicalize()
            .map_err(|e| BuildError::Build(e.to_string()))?;
        let canon_src = host
            .canonicalize()
            .map_err(|e| BuildError::Build(e.to_string()))?;
        if !canon_src.starts_with(&canon_ctx) {
            return Err(BuildError::Build(format!("COPY hors contexte : {src}")));
        }
        let target = work_root.join(dest);
        if host.is_dir() || multiple || dest.ends_with('/') {
            std::fs::create_dir_all(&target)?;
            let base = if host.is_dir() {
                target
            } else {
                target.join(host.file_name().unwrap_or_default())
            };
            if host.is_dir() {
                copy_dir_all(&host, &base)?;
            } else {
                std::fs::copy(&host, &base)?;
            }
        } else if target.exists() && target.is_dir() {
            std::fs::copy(&host, target.join(host.file_name().unwrap_or_default()))?;
        } else {
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::copy(&host, &target)?;
        }
    }
    Ok(())
}

/// ADD : local (+extraction tar) ou URL http(s) téléchargée.
async fn add_from_context(
    context: &Path,
    srcs: &[String],
    dest: &str,
    work_root: &Path,
    vars: &std::collections::HashMap<String, String>,
) -> Result<(), BuildError> {
    let mut local: Vec<String> = Vec::new();
    for src in srcs {
        let src = expand_vars(src, vars);
        if src.starts_with("http://") || src.starts_with("https://") {
            let name = src.rsplit('/').next().unwrap_or("download");
            let target = work_root.join(dest.trim_start_matches('/'));
            let file = if dest.ends_with('/') || target.exists() && target.is_dir() {
                std::fs::create_dir_all(&target)?;
                target.join(name)
            } else {
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                target
            };
            let bytes = reqwest::get(&src).await?.bytes().await?;
            std::fs::write(&file, &bytes)?;
        } else {
            local.push(src);
        }
    }
    if local.is_empty() {
        return Ok(());
    }
    // Extraction auto des archives tar locales vers dest si dossier.
    let target = work_root.join(dest.trim_start_matches('/'));
    let mut archives: Vec<String> = Vec::new();
    let mut plain: Vec<String> = Vec::new();
    for src in &local {
        if src.ends_with(".tar") || src.ends_with(".tar.gz") || src.ends_with(".tgz") {
            archives.push(src.clone());
        } else {
            plain.push(src.clone());
        }
    }
    if !plain.is_empty() {
        copy_from_context(context, &plain, dest, work_root, vars)?;
    }
    for src in &archives {
        let host = context.join(src.trim_start_matches('/'));
        std::fs::create_dir_all(&target)?;
        let file = std::fs::File::open(&host)?;
        if src.ends_with(".gz") || src.ends_with(".tgz") {
            let gz = flate2::read::GzDecoder::new(file);
            tar::Archive::new(gz).unpack(&target)?;
        } else {
            tar::Archive::new(file).unpack(&target)?;
        }
    }
    Ok(())
}

async fn run_in_rootfs(
    root: &Path,
    tier: rudocker_runtime::Tier,
    backend: &str,
    work_root: &Path,
    cfg: &BuildConfig,
    cmd: &[String],
) -> Result<i32, BuildError> {
    let env: Vec<(String, String)> = cfg.env.clone();
    let workdir = if cfg.workdir.is_empty() {
        None
    } else {
        Some(cfg.workdir.clone())
    };
    let emulate_root = cfg.user == "root" || cfg.user == "0" || cfg.user.is_empty();
    let user = if cfg.user.is_empty() {
        "root".to_string()
    } else {
        cfg.user.clone()
    };
    match backend {
        "proot" => {
            let opts = rudocker_runtime::proot::ProotOptions {
                binds: vec![],
                workdir,
                emulate_root,
                env,
            };
            rudocker_runtime::proot::run(root, work_root, &opts, cmd)
                .await
                .map_err(|e| BuildError::Build(e.to_string()))
        }
        "direct" => {
            let opts = rudocker_runtime::direct::DirectOptions {
                binds: vec![],
                workdir,
                env,
                user,
                hostname: "rudocker-build".to_string(),
            };
            rudocker_runtime::direct::run(work_root, &opts, cmd)
                .await
                .map_err(|e| BuildError::Build(e.to_string()))
        }
        "native" => {
            let exe = std::env::current_exe()
                .map_err(|e| BuildError::Build(format!("exe rudocker : {e}")))?;
            let opts = rudocker_runtime::native::NativeOptions {
                rootfs: work_root.to_path_buf(),
                cmd: cmd.to_vec(),
                env,
                workdir,
                hostname: "rudocker-build".to_string(),
                binds: vec![],
                user,
                tier,
                id: format!("build-{}", std::process::id()),
                resources: Default::default(),
                no_new_privs: true,
                readonly_rootfs: false,
            };
            rudocker_runtime::native::run_foreground(&exe, &opts)
                .await
                .map_err(|e| BuildError::Build(e.to_string()))
        }
        _ => {
            let opts = rudocker_runtime::bwrap::BwrapOptions {
                binds: vec![],
                workdir,
                env,
            };
            rudocker_runtime::bwrap::run(work_root, &opts, cmd)
                .await
                .map_err(|e| BuildError::Build(e.to_string()))
        }
    }
}

/// Finalise : tar.gz du ROOT → blob + meta + config + extracted (ROOT déplacé).
async fn finalize<F>(
    root: &Path,
    work: &Path,
    work_root: &Path,
    tag: &rudocker_core::reference::ImageRef,
    cfg: &BuildConfig,
    on_step: &mut F,
) -> Result<BuiltImage, BuildError>
where
    F: FnMut(&str),
{
    use sha2::Digest;
    // Archive tar.gz en streaming + sha256.
    let tmp_blob = work.join("layer.tar.gz");
    {
        let file = std::fs::File::create(&tmp_blob)?;
        let enc = flate2::write::GzEncoder::new(file, flate2::Compression::default());
        let mut builder = tar::Builder::new(enc);
        builder.append_dir_all(".", work_root)?;
        let enc = builder.into_inner()?;
        enc.finish()?;
    }
    let bytes = std::fs::read(&tmp_blob)?;
    let mut hasher = sha2::Sha256::new();
    hasher.update(&bytes);
    let digest = format!("sha256:{}", hex::encode(hasher.finalize()));
    let store = rudocker_core::store::Store::new(root.to_path_buf());
    store.ensure_dirs()?;
    let dest_blob = store.blob_path(&digest);
    if !dest_blob.exists() {
        std::fs::rename(&tmp_blob, &dest_blob)?;
    }
    // Config image.
    let env: Vec<String> = cfg.env.iter().map(|(k, v)| format!("{k}={v}")).collect();
    let config = rudocker_core::image_config::ImageConfig {
        User: cfg.user.clone(),
        Env: env,
        Entrypoint: cfg.entrypoint.clone(),
        Cmd: cfg.cmd.clone(),
        WorkingDir: cfg.workdir.clone(),
        Healthcheck: cfg.healthcheck.clone(),
    };
    let config_json =
        serde_json::to_vec(&config).map_err(|e| BuildError::Build(format!("config JSON : {e}")))?;
    // Digest config = sha256 du JSON (convention OCI).
    let mut hasher = sha2::Sha256::new();
    hasher.update(&config_json);
    let config_digest = format!("sha256:{}", hex::encode(hasher.finalize()));
    let config_blob = store.blob_path(&config_digest);
    if !config_blob.exists() {
        std::fs::write(&config_blob, &config_json)?;
    }
    let _ = store.save_config_json(tag, &config_json);
    let meta = rudocker_core::store::ImageMeta {
        reference: tag.to_string(),
        registry: tag.registry.clone(),
        repository: tag.repository.clone(),
        tag: tag.tag.clone(),
        manifest_digest: None,
        config_digest: config_digest.clone(),
        layers: vec![digest.clone()],
        platform_os: "linux".to_string(),
        platform_arch: std::env::consts::ARCH.to_string(),
    };
    let stored = store.save_image(tag, meta.clone())?;
    // Extracted = déplacement du ROOT (zéro recopie).
    let dest = rudocker_core::container::extracted_dir(root, tag, "linux", std::env::consts::ARCH);
    if dest.exists() {
        std::fs::remove_dir_all(&dest)?;
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::rename(work_root, &dest)?;
    let _ = std::fs::remove_dir_all(work);
    on_step(&format!("image {} prête (1 couche)", tag));
    Ok(BuiltImage {
        reference: meta.reference,
        config_digest,
        layers: vec![digest],
        rootfs: dest,
        meta_path: stored.meta_path,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_formes() {
        let instrs = parse_dockerfile(
            "FROM busybox\nENV A=1 B=2\nWORKDIR /app\nRUN echo hi && ls\nCOPY a.txt /data/\nCMD [\"sh\"]\nHEALTHCHECK --interval=30s CMD echo ok\n",
        )
        .unwrap();
        assert!(matches!(instrs[0], Instr::From { .. }));
        assert!(matches!(instrs[5], Instr::Cmd(_)));
        assert!(matches!(instrs[6], Instr::Healthcheck(_)));
    }

    #[test]
    fn from_manquant_rejete() {
        assert!(parse_dockerfile("RUN echo\n").is_err());
    }

    #[test]
    fn durees() {
        use rudocker_core::image_config::parse_duration_nanos;
        assert_eq!(parse_duration_nanos("30s"), 30_000_000_000);
        assert_eq!(parse_duration_nanos("1m30s"), 90_000_000_000);
        assert_eq!(parse_duration_nanos("500ms"), 500_000_000);
    }
}
